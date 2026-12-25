#!/bin/sh
# 从同一透明 SVG 原稿生成 macOS 所需的多分辨率 ICNS；不绘制任何背景底板。
set -eu
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
brand_dir="$script_dir/../assets/brand"
command -v rsvg-convert >/dev/null
command -v iconutil >/dev/null
mkdir -p "$brand_dir/Modu.iconset"
for size in 16 32 128 256 512; do
    rsvg-convert -w "$size" -h "$size" "$brand_dir/logo.svg" -o "$brand_dir/Modu.iconset/icon_${size}x${size}.png"
    retina=$((size * 2))
    rsvg-convert -w "$retina" -h "$retina" "$brand_dir/logo.svg" -o "$brand_dir/Modu.iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$brand_dir/Modu.iconset" -o "$brand_dir/Modu.icns"
