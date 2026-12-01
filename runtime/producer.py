"""Trusted guest entry point. OpenShell supplies this source from the host on each exec."""

import ctypes
import hashlib
import os
import re
import resource
import stat
import struct
import sys
from pathlib import Path
from typing import BinaryIO, NoReturn

ROOT = Path("/tmp/eco-producer")
INPUT = ROOT / "inputs"
OUTPUT = ROOT / "output"
WORK = ROOT / "work"
PROGRAM = ROOT / "program.sh"
LIMIT = 1024 * 1024
NAME = re.compile(rb"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
LIBC = ctypes.CDLL(None, use_errno=True)


class Rejected(Exception):
    """Only fixed public reason codes reach the host."""


def checked(value: int) -> int:
    if value < 0:
        raise OSError(ctypes.get_errno(), "kernel rejected producer isolation")
    return value


def landlock() -> None:
    # Linux UAPI, identical syscall numbers on the two pinned Linux architectures.
    create, add, restrict = 444, 445, 446
    if os.uname().machine not in ("aarch64", "x86_64") or checked(LIBC.syscall(create, 0, 0, 1)) < 6:
        raise Rejected("isolation")
    execute, write, read, read_dir = 1, 2, 4, 8
    remove = (1 << 4) | (1 << 5)
    make = (1 << 7) | (1 << 8) | (1 << 10) | (1 << 12)  # directories, regular files, FIFOs, symlinks
    refer, truncate = 1 << 13, 1 << 14
    writable = read | read_dir | write | remove | make | refer | truncate
    # Handle all ABI 6 filesystem and TCP rights. The child domain also scopes
    # abstract Unix sockets and signals, including signals to the same-UID observer.
    rules = struct.pack("=QQQ", (1 << 16) - 1, 3, 3)
    rules_fd = checked(LIBC.syscall(create, rules, len(rules), 0))
    try:
        paths = (
            ("/usr", execute | read | read_dir),
            ("/etc", read | read_dir),
            ("/dev/null", read | write | truncate),
            (INPUT, read | read_dir),
            (PROGRAM, read),
            (WORK, writable),
            (OUTPUT, writable),
        )
        for path, rights in paths:
            fd = os.open(path, os.O_PATH | os.O_CLOEXEC)
            try:
                checked(LIBC.syscall(add, rules_fd, 1, struct.pack("=Qi", rights, fd), 0))
            finally:
                os.close(fd)
        checked(LIBC.prctl(38, 1, 0, 0, 0))  # PR_SET_NO_NEW_PRIVS
        checked(LIBC.syscall(restrict, rules_fd, 0))
    finally:
        os.close(rules_fd)


def take_record(stream: BinaryIO, parent: Path, budget: int, expected: bytes | None = None) -> int:
    name, raw_size, digest = stream.readline(160).rstrip(b"\n").split(b" ")
    size = int(raw_size)
    if not NAME.fullmatch(name) or not (0 <= size <= budget) or (expected is not None and name != expected):
        raise Rejected("stage")
    data = stream.read(size)
    if len(data) != size or hashlib.sha256(data).hexdigest().encode() != digest:
        raise Rejected("stage")
    with (parent / name.decode("ascii")).open("xb") as target:
        target.write(data)
    return size


def stage(stream: BinaryIO) -> os.stat_result:
    count = int(stream.readline(8))
    if not 0 <= count <= 16:
        raise Rejected("stage")
    os.umask(0o077)
    for path in (ROOT, WORK, INPUT, OUTPUT):
        path.mkdir()
    if not take_record(stream, ROOT, 16 * 1024, b"program.sh"):
        raise Rejected("stage")
    budget = LIMIT
    for _ in range(count):
        budget -= take_record(stream, INPUT, budget)
    if stream.read(1):
        raise Rejected("stage")
    return OUTPUT.stat()


def child(write_fd: int) -> NoReturn:
    try:
        null_fd = os.open("/dev/null", os.O_RDWR)
        for fd in (0, 1, 2):
            os.dup2(null_fd, fd)
        # The one retained pipe is close-on-exec. Only our setup writes a failure byte.
        ceiling = os.sysconf("SC_OPEN_MAX")
        os.closerange(3, write_fd)
        os.closerange(write_fd + 1, ceiling)
        os.chdir(WORK)
        for key, limit in (
            (resource.RLIMIT_CPU, 3),
            (resource.RLIMIT_AS, 64 << 20),
            (resource.RLIMIT_FSIZE, LIMIT + 1),
            (resource.RLIMIT_NOFILE, 32),
            (resource.RLIMIT_NPROC, 256),
            (resource.RLIMIT_CORE, 0),
        ):
            resource.setrlimit(key, (limit, limit))
        landlock()
        os.execve(
            "/bin/sh",
            ["/bin/sh", str(PROGRAM)],
            {"PATH": "/usr/bin:/bin", "TMPDIR": str(WORK), "ECOPODS_INPUT_DIR": str(INPUT), "ECOPODS_OUTPUT_DIR": str(OUTPUT)},
        )
    except BaseException:
        os.write(write_fd, b"!")
    os._exit(125)


def supervise() -> int:
    # Reap the entire producer tree, including double-forks and non-SIGCHLD clone children.
    checked(LIBC.prctl(4, 0, 0, 0, 0))  # PR_SET_DUMPABLE
    checked(LIBC.prctl(36, 1, 0, 0, 0))  # PR_SET_CHILD_SUBREAPER
    read_fd, write_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        child(write_fd)
    os.close(write_fd)
    with os.fdopen(read_fd, "rb") as configured:
        failed = bool(configured.read(1))
    main_status = None
    while True:
        try:
            reaped, status = os.waitpid(-1, 0x40000000)  # Linux __WALL
        except ChildProcessError:
            break
        if reaped == pid:
            main_status = os.waitstatus_to_exitcode(status)
    if failed or main_status is None:
        raise Rejected("isolation")
    return main_status


def run(stream: BinaryIO) -> None:
    try:
        original = stage(stream)
    except (ValueError, OSError) as error:
        raise Rejected("stage") from error
    try:
        status = supervise()
    except OSError as error:
        raise Rejected("isolation") from error
    if status:
        print("exit", status)
    else:
        print("ready", original.st_dev, original.st_ino)


def read_output(directory: int, name: bytes) -> bytes:
    parent = os.fstat(directory)
    entry = os.stat(name, dir_fd=directory, follow_symlinks=False)
    if not stat.S_ISREG(entry.st_mode) or entry.st_nlink != 1 or entry.st_dev != parent.st_dev:
        raise Rejected("type")
    if entry.st_size > LIMIT:
        raise Rejected("size")
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_NOCTTY | os.O_CLOEXEC
    with os.fdopen(os.open(name, flags, dir_fd=directory), "rb") as file:
        opened = os.fstat(file.fileno())
        if not os.path.samestat(entry, opened) or opened.st_nlink != 1 or not stat.S_ISREG(opened.st_mode):
            raise Rejected("identity")
        data = file.read(LIMIT + 1)
        final = os.fstat(file.fileno())
    if len(data) > LIMIT:
        raise Rejected("size")
    if len(data) != opened.st_size or final.st_size != len(data) or final.st_ctime_ns != opened.st_ctime_ns:
        raise Rejected("identity")
    return data


def collect(stream: BinaryIO) -> None:
    dev, ino, name = stream.readline(128).rstrip(b"\n").split(b" ")
    if not NAME.fullmatch(name) or stream.read(1):
        raise Rejected("identity")
    directory = os.open("/tmp", DIR_FLAGS)
    try:
        for component in (ROOT.name, OUTPUT.name):
            next_fd = os.open(component, DIR_FLAGS, dir_fd=directory)
            os.close(directory)
            directory = next_fd
        original = os.fstat(directory)
        if (original.st_dev, original.st_ino) != (int(dev), int(ino)):
            raise Rejected("identity")
        data = read_output(directory, name)
    except FileNotFoundError as error:
        raise Rejected("missing") from error
    except OSError as error:
        raise Rejected("identity") from error
    finally:
        os.close(directory)
    header = f"file {len(data)} {hashlib.sha256(data).hexdigest()}\n".encode("ascii")
    sys.stdout.buffer.write(header + data)


if __name__ == "__main__":
    try:
        if os.geteuid() == 0:
            raise Rejected("isolation")
        {"run": run, "collect": collect}[sys.argv[1]](sys.stdin.buffer)
    except Rejected as error:
        print("reject", error)
