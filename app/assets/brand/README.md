# Modu 蓝色矢量图标

`logo.svg` 是当前图标的唯一矢量源，按原版建筑轮廓重建路径与蓝—青渐变。
SVG 不包含嵌入位图、背景矩形或底板，轮廓外与镂空区域透明。此蓝色素材仅用于 Dock/Finder 图标。

macOS Dock/Finder 使用由此源导出的多分辨率 `Modu.icns`；ICNS 是平台图标容器，不是矢量源。
不要用 PNG 包装成 SVG，也不要给导出产物添加背景。

从 APP 目录运行 `sh scripts/build-icon.sh` 可生成 16–1024 像素图标和 ICNS，需要
`rsvg-convert` 与 macOS `iconutil`。`python3 scripts/package.py` 会自动执行这一流程。

APP 窗口内保持黑白 LOGO：浅色主题使用 `logo-light.png`，深色主题使用 `logo-dark.png`，不使用蓝色图标。
