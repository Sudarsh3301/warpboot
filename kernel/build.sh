#!/usr/bin/env bash
# Builds the WarpBoot guest on a Linux host: Buildroot toolchain + BusyBox initramfs, then a small Linux
# kernel (allnoconfig + linux.fragment) with the initramfs built in. Outputs go to $OUT/dist:
#   Image (kernel+initramfs), vmlinux (symbols), linux.config, rootfs.cpio, hello, gpl-sources.tar.gz
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-$HERE/out}
BR_VERSION=2026.11
LINUX_VERSION=6.12.123
JOBS=$(nproc)
W=$OUT/work; D=$OUT/dist
mkdir -p "$W/overlay2/usr/bin" "$D"
cd "$W"

[ -f buildroot-$BR_VERSION.tar.gz ] || curl -fsSLO https://buildroot.org/downloads/buildroot-$BR_VERSION.tar.gz
[ -f linux-$LINUX_VERSION.tar.xz ] || curl -fsSLO https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$LINUX_VERSION.tar.xz
[ -d buildroot-$BR_VERSION ] || tar xzf buildroot-$BR_VERSION.tar.gz
[ -d linux-$LINUX_VERSION ] || tar xJf linux-$LINUX_VERSION.tar.xz

# 1. Buildroot: toolchain, then our C program into a second overlay, then the rootfs. Skipped when a cached
#    result of the same inputs is present ($BO/.warpboot-done, restored by the workflow's cache step).
BO=$W/br-out
if [ -f "$BO/.warpboot-done" ] && [ -f "$BO/images/rootfs.cpio" ]; then
  echo "--- Buildroot output restored from cache"
  CC=$(ls "$BO"/host/bin/riscv32-*linux-*-gcc | head -1)
else
  sed "s#@OVERLAYS@#$HERE/overlay $W/overlay2#" "$HERE/buildroot.defconfig" > "$W/br.defconfig"
  make -C "$W/buildroot-$BR_VERSION" O="$BO" BR2_DEFCONFIG="$W/br.defconfig" defconfig
  grep -qx BR2_TOOLCHAIN_BUILDROOT_MUSL=y "$BO/.config" || { echo "Buildroot did not accept musl"; exit 1; }
  for want in BR2_PACKAGE_PYTHON3=y BR2_PACKAGE_GIT=y BR2_RISCV_ISA_RVM=y BR2_RISCV_ISA_RVA=y BR2_RISCV_32=y BR2_RISCV_ABI_ILP32=y; do grep -qx "$want" "$BO/.config" || { echo "Buildroot config lacks $want"; exit 1; }; done
  for unwanted in BR2_RISCV_ISA_RVC=y BR2_RISCV_ISA_RVF=y; do ! grep -qx "$unwanted" "$BO/.config" || { echo "Buildroot config has $unwanted"; exit 1; }; done
  echo "--- effective Buildroot arch/libc:"; grep -E '^BR2_(TOOLCHAIN_BUILDROOT_[A-Z]+|RISCV_ISA_RV[A-Z]+|GCC_TARGET_ARCH|GCC_TARGET_ABI|RISCV_32)=' "$BO/.config"
  make -C "$BO" -j"$JOBS" toolchain
  df -h / || true
  CC=$(ls "$BO"/host/bin/riscv32-*linux-*-gcc | head -1)
  "$CC" -O2 -o "$W/overlay2/usr/bin/hello" "$HERE/hello.c"
  make -C "$BO" -j"$JOBS"
  make -C "$BO" legal-info
  df -h / || true
  # The rootfs, toolchain and legal-info are done; the package build trees are not needed any more.
  rm -rf "$BO/build"
  df -h / || true
  touch "$BO/.warpboot-done"
fi

# 2. Linux.
cd "$W/linux-$LINUX_VERSION"
sed "s#@INITRAMFS@#$BO/images/rootfs.cpio#" "$HERE/linux.fragment" > "$W/linux.fragment"
KM="make ARCH=riscv CROSS_COMPILE=${CC%gcc}"
$KM KCONFIG_ALLCONFIG="$W/linux.fragment" allnoconfig
for want in CONFIG_ARCH_RV32I=y CONFIG_MMU=y CONFIG_SERIAL_8250=y CONFIG_HVC_RISCV_SBI=y CONFIG_SIFIVE_PLIC=y CONFIG_BLK_DEV_INITRD=y CONFIG_RISCV_SBI_V01=y; do
  grep -qx "$want" .config || { echo "kernel config lacks $want"; exit 1; }
done
for unwanted in CONFIG_FPU=y CONFIG_RISCV_ISA_C=y CONFIG_SMP=y; do
  ! grep -qx "$unwanted" .config || { echo "kernel config has $unwanted"; exit 1; }
done
$KM -j"$JOBS" Image
cp arch/riscv/boot/Image vmlinux "$D/"
cp .config "$D/linux.config"
cp "$BO/images/rootfs.cpio" "$W/overlay2/usr/bin/hello" "$D/"

# 3. GPL corresponding source: Buildroot legal-info (package sources, licences, configs) + kernel source.
mkdir -p "$W/gpl/kernel"
cp "$W/linux-$LINUX_VERSION.tar.xz" "$W/linux.fragment" "$D/linux.config" "$W/gpl/kernel/"
cp "$W/br.defconfig" "$BO/.config" "$W/gpl/" 2>/dev/null || true
mkdir -p "$W/gpl/warpboot-kernel-dir"
(cd "$HERE" && tar cf - --exclude=./out .) | tar xf - -C "$W/gpl/warpboot-kernel-dir"
tar czf "$D/gpl-sources.tar.gz" -C "$W" gpl -C "$BO" legal-info
ls -l "$D"
