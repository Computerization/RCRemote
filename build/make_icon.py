"""生成 RCRemote 应用图标（多尺寸 .ico）。

设计：黑底圆角方块 + 黄色双向箭头外框 + 白色中心方块。
对应界面配色（黑/白/黄），小尺寸下也能认出是"远程连接"。
"""
from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent

BG = (14, 14, 14, 255)        # #0E0E0E
YELLOW = (255, 212, 0, 255)   # #FFD400
WHITE = (255, 255, 255, 255)

SIZE = 256
SS = 4  # 超采样倍率，保证小尺寸边缘干净
S = SIZE * SS

img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)

# 黑底圆角方块
pad = int(S * 0.04)
radius = int(S * 0.22)
d.rounded_rectangle([pad, pad, S - pad, S - pad], radius=radius, fill=BG)

# 黄色外框（细，示意"连接通道"）
inset = int(S * 0.17)
w = int(S * 0.055)
d.rounded_rectangle(
    [inset, inset, S - inset, S - inset],
    radius=int(radius * 0.75),
    outline=YELLOW,
    width=w,
)

# 左侧白色小方块
bw = int(S * 0.115)
by = S // 2 - bw // 2
bl = int(S * 0.275)
d.rounded_rectangle([bl, by, bl + bw, by + bw], radius=int(bw * 0.28), fill=WHITE)

# 右侧白色小方块
br = S - int(S * 0.275) - bw
d.rounded_rectangle([br, by, br + bw, by + bw], radius=int(bw * 0.28), fill=WHITE)

# 中间黄色双向箭头：一条横线 + 两端各一个三角
# 注意：方块间距有限，箭头必须比横线短，否则左右两个三角会在中间叠成一个菱形
cy = S // 2
lx = bl + bw + int(S * 0.03)
rx = br - int(S * 0.03)
lw = int(S * 0.030)
d.rectangle([lx, cy - lw // 2, rx, cy + lw // 2], fill=YELLOW)

ah = int(S * 0.058)   # 箭头半高
aw = int(S * 0.055)   # 箭头长度（必须 <= 横线长度的一半，否则中间会叠）
span = rx - lx
aw = min(aw, span // 2 - int(S * 0.005))
# 向左
d.polygon([(lx, cy), (lx + aw, cy - ah), (lx + aw, cy + ah)], fill=YELLOW)
# 向右
d.polygon([(rx, cy), (rx - aw, cy - ah), (rx - aw, cy + ah)], fill=YELLOW)

img = img.resize((SIZE, SIZE), Image.LANCZOS)

sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
out = ROOT / "RCRemote" / "bins" / "app" / "app.ico"
img.save(out, format="ICO", sizes=[(s, s) for s in sizes])
print(f"wrote {out}")

# 同时导出一张 256 png 便于查看
png = ROOT / "build" / "icon-preview.png"
img.save(png)
print(f"wrote {png}")
