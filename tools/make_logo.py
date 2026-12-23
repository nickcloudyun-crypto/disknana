"""生成 disknana logo：512/256 PNG + 矢量 SVG。

设计语言：深色圆角徽章 + squarified 树图色块（呼应应用主视图），
右上角月牙缺口暗示磁盘盘面。配色与 GUI 深色主题一致。
"""

from PIL import Image, ImageDraw

S = 512  # 主尺寸（4x 超采样抗锯齿）
SS = S * 4

# 调色板
BADGE = (17, 20, 28, 255)          # 徽章底 #11141c
BADGE_EDGE = (58, 64, 82, 255)     # 徽章描边 #3a4052
BLOCKS = [
    (79, 140, 255, 255),   # 主蓝 #4f8cff
    (45, 212, 191, 255),   # 青 #2dd4bf
    (245, 166, 35, 255),   # 琥珀 #f5a623
    (163, 113, 247, 255),  # 紫 #a371f7
    (240, 98, 146, 255),   # 品红 #f06292
    (96, 125, 139, 255),   # 蓝灰 #607d8b
]

# 树图布局：(x0, y0, x1, y1) 归一化到徽章内区 [0.14, 0.86]
# 经典 squarified 切分：大块左上，右上两块，底部三块
TREEMAP = [
    (0.14, 0.14, 0.60, 0.62),   # 蓝 大块
    (0.62, 0.14, 0.86, 0.40),   # 青
    (0.62, 0.42, 0.86, 0.62),   # 琥珀
    (0.14, 0.64, 0.36, 0.86),   # 紫
    (0.38, 0.64, 0.62, 0.86),   # 品红
    (0.64, 0.64, 0.86, 0.86),   # 蓝灰
]


def draw(size: int) -> Image.Image:
    img = Image.new("RGBA", (size * 4, size * 4), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    s = size * 4

    # 徽章：圆角方形 + 细描边
    d.rounded_rectangle([0, 0, s - 1, s - 1], radius=int(s * 0.22), fill=BADGE,
                        outline=BADGE_EDGE, width=max(2, s // 128))

    # 树图色块（块间留 1.5% 缝隙）
    gap = 0.015
    for (x0, y0, x1, y1), color in zip(TREEMAP, BLOCKS):
        r = [int((x0 + gap) * s), int((y0 + gap) * s),
             int((x1 - gap) * s), int((y1 - gap) * s)]
        d.rounded_rectangle(r, radius=int(s * 0.045), fill=color)

    # 磁盘暗示：右上角月牙缺口（统一在末尾按徽章轮廓裁剪，避免溢出）
    cx, cy, cr = int(s * 0.90), int(s * 0.10), int(s * 0.16)
    d.ellipse([cx - cr, cy - cr, cx + cr, cy + cr], fill=BADGE)
    d.arc([cx - cr, cy - cr, cx + cr, cy + cr], start=90, end=225,
          fill=BADGE_EDGE, width=max(2, s // 128))

    # 按徽章圆角轮廓统一裁剪 alpha
    mask = Image.new("L", img.size, 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        [0, 0, s - 1, s - 1], radius=int(s * 0.22), fill=255)
    img.putalpha(mask)

    return img.resize((size, size), Image.LANCZOS)


def svg() -> str:
    """与 PNG 对应的矢量源。"""
    def rect(x0, y0, x1, y1, color, r=23):
        g = 0.015
        rgb = "#{:02x}{:02x}{:02x}".format(*color[:3])
        return (f'<rect x="{(x0+g)*512:.0f}" y="{(y0+g)*512:.0f}" '
                f'width="{(x1-x0-2*g)*512:.0f}" height="{(y1-y0-2*g)*512:.0f}" '
                f'rx="{r}" fill="{rgb}"/>')

    blocks = "\n    ".join(rect(*t, c) for t, c in zip(TREEMAP, BLOCKS))
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512">
  <defs>
    <clipPath id="badge"><rect width="512" height="512" rx="113"/></clipPath>
  </defs>
  <rect width="512" height="512" rx="113" fill="#11141c" stroke="#3a4052" stroke-width="4"/>
  <g clip-path="url(#badge)">
    {blocks}
    <!-- 右上月牙缺口：磁盘盘面暗示 -->
    <circle cx="461" cy="51" r="82" fill="#11141c"/>
    <path d="M 461 133 A 82 82 0 0 1 379 51" fill="none" stroke="#3a4052" stroke-width="4"/>
  </g>
</svg>
"""


if __name__ == "__main__":
    import os
    os.makedirs("assets", exist_ok=True)
    draw(512).save("assets/logo.png")
    draw(256).save("assets/logo_256.png")
    with open("assets/logo.svg", "w", encoding="utf-8") as f:
        f.write(svg())
    print("已生成 assets/logo.png, assets/logo_256.png, assets/logo.svg")
