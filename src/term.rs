//! 终端状态机封装。
//!
//! alacritty_terminal 负责所有终端语义（ANSI 转义、滚动、颜色、光标），
//! 我们只做两件事：把字节喂进去，把格子读出来画。

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};

/// 一屏的大小。alacritty 的 Term 需要 Dimensions 实现。
#[derive(Clone, Copy)]
pub struct Size {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// 渲染时要画的一个格子。
pub struct DrawCell {
    pub col: usize,
    pub row: usize,
    pub ch: char,
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
    /// 宽字符占两格，第二格要跳过
    pub wide: bool,
}

pub struct Terminal {
    term: Term<VoidListener>,
    processor: Processor,
    size: Size,
}

/// 默认 16 色板（xterm 配色）。
const DEFAULT_COLORS: [Rgb; 16] = [
    Rgb { r: 0x00, g: 0x00, b: 0x00 }, // black
    Rgb { r: 0xcd, g: 0x00, b: 0x00 }, // red
    Rgb { r: 0x00, g: 0xcd, b: 0x00 }, // green
    Rgb { r: 0xcd, g: 0xcd, b: 0x00 }, // yellow
    Rgb { r: 0x00, g: 0x00, b: 0xee }, // blue
    Rgb { r: 0xcd, g: 0x00, b: 0xcd }, // magenta
    Rgb { r: 0x00, g: 0xcd, b: 0xcd }, // cyan
    Rgb { r: 0xe5, g: 0xe5, b: 0xe5 }, // white
    Rgb { r: 0x7f, g: 0x7f, b: 0x7f }, // bright black
    Rgb { r: 0xff, g: 0x00, b: 0x00 }, // bright red
    Rgb { r: 0x00, g: 0xff, b: 0x00 }, // bright green
    Rgb { r: 0xff, g: 0xff, b: 0x00 }, // bright yellow
    Rgb { r: 0x5c, g: 0x5c, b: 0xff }, // bright blue
    Rgb { r: 0xff, g: 0x00, b: 0xff }, // bright magenta
    Rgb { r: 0x00, g: 0xff, b: 0xff }, // bright cyan
    Rgb { r: 0xff, g: 0xff, b: 0xff }, // bright white
];

pub const DEFAULT_FG: Rgb = Rgb { r: 0xd8, g: 0xd8, b: 0xd8 };
pub const DEFAULT_BG: Rgb = Rgb { r: 0x18, g: 0x18, b: 0x18 };

impl Terminal {
    pub fn new(cols: usize, rows: usize) -> Self {
        let size = Size { cols, rows };
        let config = Config {
            scrolling_history: 2000,
            ..Default::default()
        };
        let term = Term::new(config, &size, VoidListener);
        Self {
            term,
            processor: Processor::new(),
            size,
        }
    }

    /// 把远端字节喂给状态机。
    pub fn feed(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.size = Size { cols, rows };
        self.term.resize(self.size);
    }

    pub fn cols(&self) -> usize {
        self.size.cols
    }

    pub fn rows(&self) -> usize {
        self.size.rows
    }

    /// 把可视区域的内容导出成待渲染的格子列表。
    pub fn cells(&self) -> Vec<DrawCell> {
        let mut out = Vec::with_capacity(self.size.cols * self.size.rows);
        let grid = self.term.grid();
        let offset = grid.display_offset();

        for row in 0..self.size.rows {
            // 行号从底部往上算，再加滚动偏移
            let line = Line(row as i32) - (offset as i32);
            for col in 0..self.size.cols {
                let point = Point::new(line, Column(col));
                let cell = &grid[point];
                let ch = cell.c;
                let fg = resolve_color(cell.fg, DEFAULT_FG);
                let bg = resolve_color(cell.bg, DEFAULT_BG);
                out.push(DrawCell {
                    col,
                    row,
                    ch,
                    fg,
                    bg,
                    bold: cell.flags.contains(alacritty_terminal::term::cell::Flags::BOLD),
                    wide: cell.flags.contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR),
                });
            }
        }
        out
    }

    /// 光标位置与是否可见。
    pub fn cursor(&self) -> Option<(usize, usize, bool)> {
        let grid = self.term.grid();
        let point = grid.cursor.point;
        // 光标在滚动区外时不可见
        let row = point.line.0;
        if row < 0 || row as usize >= self.size.rows {
            return None;
        }
        let visible = self.term.mode().contains(
            alacritty_terminal::term::TermMode::SHOW_CURSOR,
        );
        let shape = self.term.cursor_style().shape;
        // 只画块状光标（HollowBlock/Beam/Underline 先不区分）
        let _ = shape == CursorShape::Block;
        Some((point.column.0, row as usize, visible))
    }

    /// 滚轮滚动。
    pub fn scroll(&mut self, lines: i32) {
        use alacritty_terminal::grid::Scroll;
        self.term.scroll_display(Scroll::Delta(lines));
    }
}

/// 把 alacritty 的 Color 解析成实际 RGB。
fn resolve_color(color: Color, default: Rgb) -> Rgb {
    match color {
        Color::Spec(rgb) => rgb,
        Color::Named(named) => {
            let idx = named as usize;
            if idx < 16 {
                DEFAULT_COLORS[idx]
            } else if named == NamedColor::Foreground {
                DEFAULT_FG
            } else if named == NamedColor::Background {
                DEFAULT_BG
            } else {
                default
            }
        }
        Color::Indexed(idx) => {
            if (idx as usize) < 16 {
                DEFAULT_COLORS[idx as usize]
            } else if idx >= 232 {
                // 232-255 是 24 级灰阶
                let v = 8 + (idx - 232) * 10;
                Rgb { r: v, g: v, b: v }
            } else {
                // 16-231 是 6×6×6 色立方
                let i = idx - 16;
                let r = (i / 36) % 6;
                let g = (i / 6) % 6;
                let b = i % 6;
                let scale = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgb {
                    r: scale(r),
                    g: scale(g),
                    b: scale(b),
                }
            }
        }
    }
}
