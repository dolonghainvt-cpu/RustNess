#!/usr/bin/env bash
# Tải image Arch Linux cloud chính thức làm image gốc cho RustNess.
# Mỗi VM của agent sẽ dùng một overlay qcow2 trên image này, image gốc không bị sửa.
#
# Biến môi trường (tùy chọn):
#   RUSTNESS_HOME        thư mục làm việc (mặc định: ./.rustness)
#   RUSTNESS_BASE_IMAGE  đường dẫn đích của image (mặc định: $RUSTNESS_HOME/images/archlinux-base.qcow2)
#   ARCH_IMAGE_URL       URL image (mặc định: mirror chính thức của Arch Linux)
#   ARCH_IMAGE_SHA256    nếu đặt, kiểm tra SHA-256 của image đã tải
#   RUSTNESS_DISK_SIZE   nếu đặt (ví dụ 20G), tăng dung lượng ảo của image gốc
set -euo pipefail

HOME_DIR="${RUSTNESS_HOME:-$PWD/.rustness}"
OUT="${RUSTNESS_BASE_IMAGE:-$HOME_DIR/images/archlinux-base.qcow2}"
URL="${ARCH_IMAGE_URL:-https://geo.mirror.pkgbuild.com/images/latest/Arch-Linux-x86_64-cloudimg.qcow2}"

need() {
  command -v "$1" >/dev/null 2>&1 || { echo "thiếu công cụ: $1" >&2; exit 1; }
}
need curl
need qemu-img

mkdir -p "$(dirname "$OUT")"
if [[ -f "$OUT" ]]; then
  echo "Đã có image gốc: $OUT"
  exit 0
fi

echo "Đang tải $URL"
curl -fL --retry 3 -o "$OUT.part" "$URL"

if [[ -n "${ARCH_IMAGE_SHA256:-}" ]]; then
  echo "$ARCH_IMAGE_SHA256  $OUT.part" | sha256sum -c -
fi

if [[ -n "${RUSTNESS_DISK_SIZE:-}" ]]; then
  qemu-img resize "$OUT.part" "$RUSTNESS_DISK_SIZE"
fi

# Kiểm tra định dạng trước khi nhận image.
qemu-img info "$OUT.part" | grep -q 'file format: qcow2' || { echo "image không phải qcow2" >&2; rm -f "$OUT.part"; exit 1; }
mv "$OUT.part" "$OUT"
echo "Đã tạo image gốc: $OUT"
