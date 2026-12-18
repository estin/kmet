Exactly! What you're seeing is **ANSI truecolor block art**, not a conventional image rendered inside the terminal.

The trick is to represent the logo as a grid of colored pixels and use Unicode block characters to render those pixels.

For Kmet, I'd use this approach. It gives you the pixel-art aesthetic while remaining native to Ratatui.

## **1. How it works**

The most useful character is `▀` (Upper Half Block).

Each terminal character cell represents two vertical pixels:

## **▀**

One terminal cell

### **TOP**

### **BOTTOM**

The foreground color paints the upper half; the background color paints the lower half.

For example:

```
▀ = foreground color / background color
```

With 24-bit RGB colors, each terminal cell can display two independently colored pixels.

This is why the logo can look surprisingly detailed.

## **2. Implement it in Ratatui**

You can implement a reusable pixel-art renderer.

```
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};

pub fn render_pixels(
    area: Rect,
    buf: &mut Buffer,
    pixels: &[[u8; 4]],
    width: usize,
    height: usize,
) {
    for x in 0..width.min(area.width as usize) {
        for y in (0..height.min(area.height as usize * 2)).step_by(2) {
            let top = pixels[y * width + x];
            let bottom = if y + 1 < height {
                pixels[(y + 1) * width + x]
            } else {
                [0, 0, 0, 0]
            };

            let top_color = Color::Rgb(top[0], top[1], top[2]);
            let bottom_color =
                Color::Rgb(bottom[0], bottom[1], bottom[2]);

            let (symbol, fg, bg) = match (top[3] > 0, bottom[3] > 0) {
                (true, true) => ("▀", top_color, bottom_color),
                (true, false) => ("▀", top_color, Color::Reset),
                (false, true) => ("▄", bottom_color, Color::Reset),
                (false, false) => (" ", Color::Reset, Color::Reset),
            };

            buf.set_string(
                area.x + x as u16,
                area.y + (y / 2) as u16,
                symbol,
                Style::default().fg(fg).bg(bg),
            );
        }
    }
}
```

Here `pixels` is a row-major RGBA pixel array.

You can create it from:

- A manually designed pixel-art sprite.
- A PNG converted into RGBA pixels.
- A palette-indexed sprite.

I'd personally design Kmet as a small pixel-art sprite and use a fixed color palette.

## **3. Designing the Kmet logo**

I'd create a 48×48 or 64×64 pixel sprite.

## **Kmet**

# **⚔**

Sword

# **⌂**

Fort

# **>\_**

Terminal

**WOODEN FORT · SWORD · TERMINAL**

Suggested palette:

| Color      | Hex       |
| ---------- | --------- |
| Parchment  | `#F2D5A0` |
| Gold       | `#D99A28` |
| Rust       | `#A65A32` |
| Red        | `#A83228` |
| Dark wood  | `#493124` |
| Background | `#1C1C1C` |

## **4. Alternative: use an indexed pixel sprite**

For a project like Kmet, I'd actually store the logo as a simple text-based pixel map rather than a PNG.

For example:

```
const LOGO: &[&str] = &[
    "       111111       ",
    "     112222211      ",
    "    12222222221     ",
    "   1222200222221    ",
    "   1222222222221    ",
    "    11222222211     ",
];

const PALETTE: &[(char, (u8, u8, u8))] = &[
    ('1', (217, 154, 40)),
    ('2', (166, 90, 50)),
];
```

This makes the artwork:

- Version-controlled in Git.
- Easy to edit.
- Independent of image rendering libraries.
- Easy to recolor using your theme.

You can build a renderer that translates the character map into terminal cells.

## **5. Existing libraries worth investigating**

- [Ratatui](https://github.com/ratatui/ratatui?utm_source=chatgpt.com) — rendering and layout.
- [ratatui-image](https://github.com/benjajaja/ratatui-image?utm_source=chatgpt.com) — image protocol support and terminal image rendering.
- [AnsiLove](https://github.com/ansilove/ansilove?utm_source=chatgpt.com) — ANSI and classic terminal artwork.

## **My recommendation for Kmet**

Recommended architecture

I'd implement a small independent crate/module called `pixel_art`:

```
pixel_art/
├── mod.rs
├── sprite.rs
├── palette.rs
├── renderer.rs
└── assets/
    ├── kmet.sprite
    └── kmet-small.sprite
```

Use half-block rendering (`▀` / `▄`) with RGB colors.

**One important detail:** terminal cells are not square. A 48×48 pixel sprite will occupy approximately 48 columns × 24 rows. Design your sprite with this aspect ratio in mind.

This approach should give Kmet the same visual character as Ante's logo, without requiring Kitty graphics, image protocols, or external image rendering.
