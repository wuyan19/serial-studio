#!/usr/bin/env python3
# 生成 icon-source.svg：Apple 标准 squircle 底 + S 形信号线与收发端点。
#
# 对齐 Apple macOS 应用图标规范：
# - 1024 画布，四周留 100px 透明边距（可见图形 ~824px，即 80%）—— macOS 图标需此留白，
#   否则比系统图标显大。
# - 底形用 Apple 标准连续曲率圆角（平滑圆角矩形）：直边 → 三次贝塞尔 → 圆弧 →
#   三次贝塞尔拼接，曲率连续；既非圆弧矩形（G1 不连续），也非整体超椭圆（无平直
#   边、角部偏尖，与系统图标并排能看出差别）。构造同 Figma「corner smoothing」
#   （figma.com/blog/desperately-seeking-squircles；实现按 MartinRGB/
#   Figma_Squircles_Approximation 与 figma-squircle 移植）。
#   参数按本机 macOS 系统图标实测（遮罩 412px@512 亚像素边界最小二乘）：圆角
#   半径 = 图形边长 × 0.225（824 → 185.4），平滑系数 ξ = 0.6（Figma 匹配
#   Apple 图标的取值）；残差 rms ≈ 0.3px@512。
#
# 运行 python gen-icon.py，生成 SVG 和各平台图标。
# Windows 使用较小的透明边距，不能只用默认 SVG 覆盖全部资源。
import math
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parent

ART = 824          # 可见图形边长（1024 - 2*100 留白）
PAD = 100
A = ART / 2        # 半边 = 412
CX = CY = 512.0

RADIUS_F = 0.225   # 圆角半径 / 图形边长（824 → 185.4，Apple 图标实测）
SMOOTHING = 0.6    # 平滑系数 ξ：0=普通圆角矩形，0.6≈Apple 图标形状

# ---- 单个圆角区的参数（figma-squircle 的 getPathParamsForCorner）----
R = ART * RADIUS_F
xi = min(SMOOTHING, A / R - 1.0)        # 空间不足时压低平滑（Figma 的回退）
p = (1.0 + xi) * R                       # 圆角区沿边的总占用
arc_measure = 90.0 * (1.0 - xi)          # 圆弧角度（ξ=0 时 90°，越大弧越短）
arc_len = math.sin(math.radians(arc_measure) / 2.0) * R * math.sqrt(2.0)  # 圆弧弦长
angle_alpha = math.radians((90.0 - arc_measure) / 2.0)
p3p4 = R * math.tan(angle_alpha / 2.0)   # 控制点 P3、P4 间距
angle_beta = math.radians(45.0 * xi)
c = p3p4 * math.cos(angle_beta)
d = c * math.tan(angle_beta)
b = (p - arc_len - c - d) / 3.0
a = 2.0 * b


def f(v: float) -> str:
    return f"{v:.2f}".rstrip("0").rstrip(".")


lo, hi = PAD, PAD + ART
squircle = f"""
    M {f(hi - p)} {f(lo)}
    c {f(a)} 0 {f(a + b)} 0 {f(a + b + c)} {f(d)}
    a {f(R)} {f(R)} 0 0 1 {f(arc_len)} {f(arc_len)}
    c {f(d)} {f(c)} {f(d)} {f(b + c)} {f(d)} {f(a + b + c)}
    L {f(hi)} {f(hi - p)}
    c 0 {f(a)} 0 {f(a + b)} {f(-d)} {f(a + b + c)}
    a {f(R)} {f(R)} 0 0 1 {f(-arc_len)} {f(arc_len)}
    c {f(-c)} {f(d)} {f(-(b + c))} {f(d)} {f(-(a + b + c))} {f(d)}
    L {f(lo + p)} {f(hi)}
    c {f(-a)} 0 {f(-(a + b))} 0 {f(-(a + b + c))} {f(-d)}
    a {f(R)} {f(R)} 0 0 1 {f(-arc_len)} {f(-arc_len)}
    c {f(-d)} {f(-c)} {f(-d)} {f(-(b + c))} {f(-d)} {f(-(a + b + c))}
    L {f(lo)} {f(lo + p)}
    c 0 {f(-a)} 0 {f(-(a + b))} {f(d)} {f(-(a + b + c))}
    a {f(R)} {f(R)} 0 0 1 {f(arc_len)} {f(-arc_len)}
    c {f(c)} {f(-d)} {f(b + c)} {f(-d)} {f(a + b + c)} {f(-d)}
    Z"""

# 两段半圆与三条平行线构成 S，收发端点绕中心对称。
svg = f"""<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">
  <path d="{squircle}" fill="#ffffff" />
  <g transform="rotate(-24 512 512)" fill="#000">
    <path d="M588 308 H407 A102 102 0 0 0 407 512 H617 A102 102 0 0 1 617 716 H436"
          fill="none" stroke="#000" stroke-width="100" stroke-linecap="round"/>
    <circle cx="744" cy="308" r="56"/>
    <circle cx="280" cy="716" r="56"/>
  </g>
</svg>
"""


def export(source, output):
    subprocess.run(["cargo", "tauri", "icon", source, "-o", output], cwd=ROOT, check=True)


source = ROOT / "icon-source.svg"
icons = ROOT / "icons"
source.write_text(svg, encoding="utf-8")

# Windows 任务栏 24px 图标每边约留 1px。只缩小取景框，底板与字形同步放大。
win_size = round(ART * 24 / 22)


def windows_svg(size):
    inset = (1024 - size) / 2
    return svg.replace('viewBox="0 0 1024 1024"',
                       f'viewBox="{inset:g} {inset:g} {size} {size}"')


with TemporaryDirectory() as tmp:
    work = Path(tmp)
    win_source = work / "windows.svg"
    win_source.write_text(windows_svg(win_size), encoding="utf-8")
    export(source, work / "default")
    export(win_source, work / "windows")
    icons.mkdir(exist_ok=True)
    # 系统托盘占用空间小，去掉外圈透明留白，保留圆角。
    tray_source = work / "tray.svg"
    tray_source.write_text(windows_svg(ART), encoding="utf-8")
    subprocess.run(["cargo", "tauri", "icon", tray_source, "-p", "32", "-o", work / "tray"],
                   cwd=ROOT, check=True)
    shutil.copyfile(work / "tray" / "32x32.png", icons / "tray-windows.png")
    for asset in (work / "default").iterdir():
        if asset.is_file():
            if asset.suffix == ".ico" or asset.name.endswith("Logo.png"):
                asset = work / "windows" / asset.name
            shutil.copyfile(asset, icons / asset.name)
