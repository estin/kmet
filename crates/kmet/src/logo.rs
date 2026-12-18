use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::Widget};

// Base sprite for the "kmet" wordmark and sword. The full logo renders it at
// 2x scale; the compact logo renders it at 1x scale.
const LOGO_SPRITE: &[&str] = &[
    "....................P.",
    "P.P.P.P.P..PP...P...P.",
    "PP..PPPPP.P..P.PPP..P.",
    "P...P.P.P.PPPP..P..GGG",
    "PP..P.P.P.P.....P...R.",
    "P.P.P.P.P..PPP..PP..R.",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogoVariant {
    Full,
    Compact,
}

impl LogoVariant {
    pub const fn scale(self) -> u16 {
        match self {
            Self::Full => 2,
            Self::Compact => 1,
        }
    }

    /// Return the logo size in terminal cells: `(columns, rows)`.
    pub fn cells(self) -> (u16, u16) {
        let scale = self.scale();
        let width = u16::try_from(
            LOGO_SPRITE
                .iter()
                .map(|line| line.chars().count())
                .max()
                .unwrap_or_default(),
        )
        .unwrap_or(u16::MAX);
        let height = u16::try_from(LOGO_SPRITE.len()).unwrap_or(u16::MAX);
        (
            width.saturating_mul(scale),
            height.saturating_mul(scale).div_ceil(2),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogoPalette {
    pub parchment: Color,
    pub gold: Color,
    pub red: Color,
    pub rust: Color,
    pub dark_wood: Color,
    pub muted: Color,
}

impl LogoPalette {
    const fn color(self, symbol: char) -> Option<Color> {
        match symbol {
            'P' => Some(self.parchment),
            'G' => Some(self.gold),
            'R' => Some(self.red),
            'w' => Some(self.rust),
            'D' => Some(self.dark_wood),
            'M' => Some(self.muted),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Logo {
    pub variant: LogoVariant,
    pub palette: LogoPalette,
    pub background: Color,
}

impl Widget for Logo {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let scale = self.variant.scale();
        let base_width = LOGO_SPRITE
            .iter()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        let base_height = LOGO_SPRITE.len();
        let width = u16::try_from(base_width)
            .unwrap_or(u16::MAX)
            .saturating_mul(scale);
        let pixel_height = u16::try_from(base_height)
            .unwrap_or(u16::MAX)
            .saturating_mul(scale);
        let cell_height = pixel_height.div_ceil(2);
        if width == 0 || cell_height == 0 {
            return;
        }

        let origin_x = area.x + area.width.saturating_sub(width) / 2;
        let origin_y = area.y + area.height.saturating_sub(cell_height) / 2;

        for row in 0..cell_height {
            let y = origin_y + row;
            if y >= area.bottom() {
                break;
            }

            for col in 0..width {
                let x = origin_x + col;
                if x >= area.right() {
                    break;
                }
                let top = self.pixel(col, row * 2, base_width, scale);
                let bottom = self.pixel(col, row * 2 + 1, base_width, scale);

                let (symbol, fg, bg) = match (top, bottom) {
                    (None, None) => continue,
                    (Some(top), None) => ("▀", top, self.background),
                    (None, Some(bottom)) => ("▄", bottom, self.background),
                    (Some(top), Some(bottom)) => ("▀", top, bottom),
                };

                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(symbol).set_fg(fg).set_bg(bg);
                }
            }
        }
    }
}

impl Logo {
    fn pixel(&self, col: u16, row: u16, base_width: usize, scale: u16) -> Option<Color> {
        let source_col = (col / scale) as usize;
        let source_row = (row / scale) as usize;
        if source_col >= base_width || source_row >= LOGO_SPRITE.len() {
            return None;
        }
        LOGO_SPRITE[source_row]
            .chars()
            .nth(source_col)
            .and_then(|symbol| self.palette.color(symbol))
    }
}
