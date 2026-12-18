# Sourced by the justfile's run recipes. Keep the private umask out of Cargo and
# the commands the applications run on the developer's behalf.
dev="${XDG_STATE_HOME:-$HOME/.local/state}/skyhook-dev"

dev_dir() (
    umask 077
    mkdir -p -- "$1"
    # Repair earlier runs, but never chmod a caller's directory or a link's target.
    if [[ $1 == "$dev/$2" && ! -L $dev && ! -L $1 ]]; then
        chmod 700 -- "$dev" "$1"
    fi
)

# Never replace an edited configuration.
dev_config() (
    umask 077
    dev_dir "$(dirname -- "$1")" "$2"
    if [[ ! -e $1 ]]; then
        printf '%s\n' "$3" > "$1"
    elif [[ $1 == "$dev/$2/config.yaml" && -f $1 && ! -L $1 ]]; then
        chmod 600 -- "$1"
    fi
)

dev_daemon() {
    export SKYHOOK_STATE_DIR="${SKYHOOK_STATE_DIR:-$dev/daemon}"
    export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-$dev/runtime}"
}
