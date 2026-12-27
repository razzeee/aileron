#!/usr/bin/bash
set -euo pipefail
umask 077

usage() {
    echo "Usage: vm.sh workstation|silverblue install ISO | setup | snapshot first-use|ready | run first-use|ready" >&2
    exit 2
}

case ${1:-} in workstation|silverblue) variant=$1 ;; *) usage ;; esac
action=${2:-}
source=${3:-}
case "$action:$source:$#" in
    install:?*:3) iso=$(realpath -e -- "$source"); test -f "$iso" ;;
    setup::2|snapshot:first-use:3|snapshot:ready:3|run:first-use:3|run:ready:3) ;;
    *) usage ;;
esac

root=${ASSIST_VM_DIR:?Set ASSIST_VM_DIR to a private directory on the test volume}
ram=${ASSIST_VM_RAM_GIB-24}
case $ram in
    24) cpus=8; size=100G ;;
    8|4) cpus=$((ram / 2)); size=40G; root=$root/guided-${ram}G ;;
    *) echo "ASSIST_VM_RAM_GIB must be 4, 8 or 24" >&2; exit 2 ;;
esac
mkdir -p -- "$root/$variant"
cd -- "$root/$variant"
exec 9>.lock
flock -n 9 || { echo "Guest already in use" >&2; exit 1; }

if [[ $action == snapshot ]]; then
    [[ -f setup.qcow2 && ! -e $source.qcow2 ]] || {
        echo "Expected a setup disk and a new snapshot name" >&2
        exit 1
    }
    qemu-img check -q setup.qcow2
    mv setup.qcow2 "$source.qcow2"
    if ! qemu-img create -q -f qcow2 -F qcow2 -b "$source.qcow2" setup.qcow2; then
        mv "$source.qcow2" setup.qcow2
        exit 1
    fi
    exit 0
fi

[[ -r /dev/kvm && -w /dev/kvm ]] || { echo "KVM is unavailable" >&2; exit 1; }
awk -v ram="$ram" '/^MemAvailable:/ {available=$2} END {exit !(available >= ram*1024*1024)}' /proc/meminfo || {
    echo "Guest needs $ram GiB available memory" >&2
    exit 1
}
disk=setup.qcow2
args=(-enable-kvm -cpu host -smp "$cpus" -m "${ram}G" -vga std -name "assist-$variant"
      -smbios "type=1,product=Aileron recovery $variant")
if [[ $action == install ]]; then
    [[ ! -e $disk ]] || { echo "Setup disk already exists" >&2; exit 1; }
    qemu-img create -q -f qcow2 "$disk" "$size"
    args+=(-cdrom "$iso" -boot once=d)
fi
if [[ $action == run ]]; then
    [[ -f $source.qcow2 ]] || { echo "Missing snapshot: $source" >&2; exit 1; }
    scratch=$(mktemp -d ./run.XXXXXXXX)
    disk=$scratch/guest.qcow2
    trap 'rm -f -- "$disk"; rmdir -- "$scratch"' EXIT
    qemu-img create -q -f qcow2 -F qcow2 -b "../$source.qcow2" "$disk"
fi
if [[ $action != run || $source == first-use ]]; then
    args+=(-nic user,model=virtio-net-pci,mac=52:54:00:00:00:01)
elif [[ -z ${ASSIST_TAP:-} ]]; then
    args+=(-nic none)
fi
if [[ -n ${ASSIST_TAP:-} ]]; then
    [[ $ASSIST_TAP =~ ^[[:alnum:]_.-]+$ ]] || usage
    args+=(-nic "tap,ifname=$ASSIST_TAP,script=no,downscript=no,model=virtio-net-pci,mac=52:54:00:00:00:02")
fi
qemu-system-x86_64 "${args[@]}" -drive "file=$disk,format=qcow2,if=virtio"
