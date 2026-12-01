# 在 Linux MicroVM 中运行作业

`ecopods run` 在全新的 OpenShell MicroVM 中执行调用方提供的 shell 脚本。作业从只读目录读取声明的输入，在独立的工作目录中处理数据，并将待交付文件写入输出目录。宿主只取回工作流声明的单个普通文件。下面的预订 API 示例从字段清单生成 OpenAPI 文档。

Rust 客户端内嵌 `runtime/producer.py`，并在同一微机中分两次启动这段管理代码。第一次调用核对输入、运行作业并等待进程树退出。第二次调用打开声明的输出文件，将其长度、SHA-256 和原始字节返回宿主。宿主据此生成导出记录。

## 在 Apple Silicon 上启动独立 Linux MicroVM

需要支持 Hypervisor.framework 的 macOS，以及 e2fsprogs 1.43 或更高版本的 `mke2fs`、`debugfs` 和 `e2fsck`。启动器默认在 `/opt/homebrew/opt/e2fsprogs/sbin` 查找这三个可执行文件。其他安装目录可通过 `ECOPODS_E2FSPROGS_SBIN` 指定。首次启动需要访问 Docker 官方镜像仓库。

在仓库根目录的第一个终端运行以下命令。脚本将三个上游压缩包写入私有临时目录，按发布清单校验 SHA-256，再解压指定的可执行文件。[OpenShell v0.1.10 发布清单](https://github.com/ai-openshell/openshell/releases/expanded_assets/v0.1.10)

```bash
ep_tools=$(mktemp -d /private/tmp/eco-pods-tools.XXXXXX)
(
  set -eu
  cd "$ep_tools"
  for component in openshell openshell-gateway openshell-driver-vm; do
    archive="${component}-aarch64-apple-darwin.tar.gz"
    curl -fLsS -o "$archive" "https://github.com/ai-openshell/openshell/releases/download/v0.1.10/$archive"
  done
  /usr/bin/shasum -a 256 -c <<'SUMS'
52ec0b11a183e69086d048c1dfd921a424e2c23617647d9df3e5938df3bf3caa  openshell-aarch64-apple-darwin.tar.gz
57b40e9b9cdbf609aa209a0fdc2a5bf8a9c8116437bc1e6a288835b6d435e66b  openshell-gateway-aarch64-apple-darwin.tar.gz
509c68527483cedf6d4fc2459ad849b161b4630fde2dbde3aaa16bfbf9bfe563  openshell-driver-vm-aarch64-apple-darwin.tar.gz
SUMS
  for component in openshell openshell-gateway openshell-driver-vm; do
    tar -xzf "${component}-aarch64-apple-darwin.tar.gz" "$component"
  done
) && bash runtime/start-microvm.sh "$ep_tools/gateway-state" "$ep_tools"
```

启动器创建权限为 `0700` 的新目录，在其中生成专用 mTLS 证书、签名密钥、镜像缓存和 SQLite 数据库。单个 gateway 监听 `127.0.0.1:21687`。如该端口已占用，可在命令末尾指定其他端口。启动器输出供第二个终端使用的 `export` 命令。

在第二个终端进入仓库根目录，运行打印出的 `export` 命令，再执行以下命令。

```bash
cargo build --locked
ep_state=$(mktemp -d)
./target/debug/ecopods install examples/workflows/api/workflow.json --state "$ep_state"
./target/debug/ecopods run examples/workflows/api/producer.sh \
  --input reservation.fields=examples/workflows/api/reservation.fields \
  --id reservation-v1 --state "$ep_state" --json
./target/debug/ecopods gate reservation-v1 --to clients --state "$ep_state"
```

使用完毕后，在第一个终端按 `Ctrl-C` 停止前台 gateway。运行器按名称和独占标签删除每次分配的微机，并核对删除结果。gateway 的状态目录保留在本机，其中含客户端证书私钥。

## Linux 主机

在专用 Linux 主机上安装 OpenShell v0.1.10，并配置同版本的 MicroVM 驱动。管理型作业要求 Linux 客体支持 Landlock ABI 6。旧版构建索引回放也支持同版本的 Docker 和 Podman 驱动。客户端支持 `aarch64` 和 `x86_64` 的 v0.1.10 官方 Linux musl CLI 发行压缩包。将 CLI 加入 `PATH`，或将其绝对路径写入 `ECOPODS_OPENSHELL_BIN`。使用本机 mTLS 端点注册专用 gateway，名称固定为 `eco-pods`。[OpenShell 安装](https://docs.nvidia.com/openshell/v0.1.10/about/installation) · [运行时与驱动](https://docs.nvidia.com/openshell/v0.1.10/how-it-works/sandboxes/runtimes)

```bash
openshell gateway add https://127.0.0.1:17670 --local --name eco-pods
openshell --gateway eco-pods gateway info --output json
openshell policy lint runtime/openshell-policy.json
```

`gateway info` 应报告 `healthy`，gateway 和唯一的 compute driver 都须为 `0.1.10`。MicroVM 部署应将 `bootstrap_image` 和 `default_image` 固定为启动器中的同一引用，使已校验的启动盘可按摘要复用。本次端到端验证使用 Apple Silicon 上的 `vm` 驱动和 Linux aarch64 客体。

## 作业可访问的数据

| 位置或参数 | 行为与限制 |
| --- | --- |
| 作业脚本 | UTF-8，1 至 16384 字节，由客体的 `/bin/sh` 解释。 |
| `ECOPODS_INPUT_DIR` | 只读目录。最多 16 个声明文件，原始字节合计至多 1 MiB。 |
| 作业当前目录、`TMPDIR` | 本次运行专用的空工作目录，供脚本读写中间文件。 |
| `ECOPODS_OUTPUT_DIR` | 可写目录。宿主回收工作流 `export` 指定的文件，最大 1 MiB。其他文件随微机删除。 |
| 输入和输出文件名 | 1 至 64 个 ASCII 字符。首字符为字母或数字，其余还能使用 `.`、`_` 和 `-`。 |

宿主先校验 CLI 摘要、本机 mTLS 注册、gateway 和 VM 驱动版本，再以固定 OCI 摘要创建微机，并核对完整的生效策略。文件内容只通过标准输入传输。客体逐文件校验长度和 SHA-256。宿主目录留在宿主上，作业环境仅包含系统命令搜索路径、临时目录和两个数据目录。

作业在非根用户下运行。Landlock 将其写权限限制在工作目录、输出目录及 `/dev/null`，并限制对隔离域外进程发信号、连接抽象 Unix 套接字以及 TCP 连接。OpenShell 的网络规则为空，创建微机时关闭 provider 自动附加。每个作业进程最多使用 3 秒 CPU、64 MiB 虚拟内存和 32 个文件描述符。同一用户的进程数上限为 256。OpenShell 为执行和回收分别设置 10 秒时限。

宿主信任本地 gateway、VM 驱动、客体内核、固定镜像和随程序内嵌的客体管理代码。管理代码在启动 shell 之前登记输出目录的设备号和 inode。作业的标准输入、输出和错误流均连接到 `/dev/null`。管理进程使用 Linux child subreaper 等待 shell 及其所有后代退出，包括脱离终端的后台进程。作业非零退出或后代逾期结束时，本次运行失败。

作业完成后，宿主另发一条命令启动回收器。回收器逐层打开目录并拒绝符号链接，核对原始输出目录身份，只读取声明位置上链接计数为 1 的普通文件。宿主对回收器送回的原始字节重新计算长度与 SHA-256。导出记录绑定输入、脚本、输出内容、沙箱实例名和运行时实现摘要。各接收方随后按自己的契约判断这份文件能否交付。

## 构建索引回放

`ecopods trial examples/stale.patch --backend openshell --json` 会将真实补丁应用到固定的 `job.sh`，分别在评审和预览接收域回放构建事件。每个接收域另有一个独立的参考单元。给定最新构建 40 和事件顺序 `41, 43, 42`，参考实现保留预览指针 43，示例补丁将指针回退到 42。两者都能完整归档评审记录。

| 输入 | 处理方式 |
| --- | --- |
| `examples/stale.json`、`examples/healthy.json` | 读取有限的声明式规则。`declarative` 在宿主解释规则，`openshell` 在隔离单元执行由同一规则生成的固定指令。 |
| 以 `#!/bin/sh` 开头的 UTF-8 文件 | 在 OpenShell 的非根进程中执行，宿主按原始字节计算摘要。 |
| `examples/stale.patch` | 接受仅修改 `a/job.sh` 至 `b/job.sh` 的 unified diff。在隔离单元用 `git apply` 应用到随程序内嵌的基线。 |

每个产物最多 16 KiB。宿主每次只发送一个事件。作业的位置参数依次为接收域、到达的构建号和当前预览指针。作业可向标准输出写入一条 `archive N`、`point N` 或 `hold`。宿主核对接收域和 `N`，把有效动作应用到本地影子状态，再从独立契约计算期望状态。非法动作、非零退出码或状态不符记为该单元 `failed`。单元执行中断记为 `unavailable`，保留已观察到的事件，其他单元继续执行。全局运行时预检失败时，命令报错并终止。

OpenShell 为每个角色和接收域组合创建独立沙箱。四个单元使用同一份起点和事件顺序。证据包含产物、基线、checkpoint、事件、契约、策略、拓扑的摘要，以及每个事件前后的观测和期望状态。同一接收域的参考与候选都满足契约，该域的试验才合格。基本接收资格要求固定序列 `41, 43, 42`，已批准的回归案例使用各自的事件序列作附加检查。

### 构建索引回放的运行边界

运行器先校验 CLI 的可执行文件摘要、gateway 注册方式、驱动和版本，再核对单元实际生效的完整策略。该策略要求硬 Landlock、非根身份和空网络规则，只允许写入客体的 `/tmp` 与 `/dev/null`。原始产物通过标准输入逐步送入客体，每次执行前重新校验哈希。宿主只按上述动作格式解析沙箱输出。

MicroVM 启动器固定 1 个 vCPU、768 MiB 内存和 256 MiB 可写覆盖盘。作业的每个进程限制 3 秒 CPU 时间、64 MiB 虚拟内存和 32 个文件描述符，同一用户最多拥有 256 个进程。OpenShell 为每个事件设置 6 秒超时。一条动作最多 64 字节。回放最多接受 32 个正构建号。`declarative` 只接受声明式 JSON，原始脚本与补丁使用 OpenShell。
