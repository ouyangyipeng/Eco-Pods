# Invoked only inside OpenShell. stdin contains the exact artifact bytes.
set -eu
umask 077
ulimit -t 3
ulimit -v 65536
ulimit -f 64
ulimit -n 32
ulimit -u 256
ulimit -c 0

work=$(/usr/bin/mktemp -d /tmp/eco-step.XXXXXX)
cd "$work"
/usr/bin/cat > artifact
actual=$(/usr/bin/sha256sum artifact)
[ "${actual%% *}" = "$1" ] || exit 70
case "$2" in
    manifest) printf '%s' "$3" > job.sh ;;
    patch)
        printf '%s' "$3" > job.sh
        if ! /usr/bin/git apply --whitespace=nowarn artifact >&2; then
            printf 'job-failed 65\n'
            exit 0
        fi
        ;;
    shell) /usr/bin/cp artifact job.sh ;;
    *) exit 64 ;;
esac
if /usr/bin/env -i PATH=/usr/bin:/bin /bin/sh ./job.sh "$4" "$5" "$6" > response; then
    if [ -f response ] && [ "$(/usr/bin/wc -c < response)" -le 64 ]; then
        printf 'action '
        /usr/bin/cat response
    else
        printf 'invalid-action\n'
    fi
else
    printf 'job-failed %s\n' "$?"
fi
