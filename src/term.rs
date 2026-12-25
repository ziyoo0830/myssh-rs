//! 终端状态机封装。
//!
//! alacritty_terminal 负责所有终端语义（ANSI 转义、滚动、颜色、光标），
//! 我们只做两件事：把字节喂进去，把格子读出来画。

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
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
    /// 文本选区（屏幕坐标 col,row）：start_col,start_row,end_col,end_row。
    /// 鼠标拖选时记录，Ctrl+C 复制后清除。滚动时清除（简化，不跟随内容）。
    selection: Option<(usize, usize, usize, usize)>,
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
            selection: None,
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
            // alacritty 的行号自底向上：0 是光标行，屏幕最上面一行是 rows-1。
            // 所以屏幕行 row 对应 Line(rows-1-row)，再减去滚动的向上偏移。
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
        let line = point.line.0;
        if line < 0 || line as usize >= self.size.rows {
            return None;
        }
        let row = line as usize;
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
        // 滚动后选区的内容位置变了，简化：清除选区
        self.selection = None;
    }

    /// 设置文本选区（屏幕坐标，两端点任意顺序）。
    pub fn set_selection(&mut self, c1: usize, r1: usize, c2: usize, r2: usize) {
        // 规整成 start<=end
        let (sc, sr) = if (r1, c1) <= (r2, c2) { (c1, r1) } else { (c2, r2) };
        let (ec, er) = if (r1, c1) <= (r2, c2) { (c2, r2) } else { (c1, r1) };
        self.selection = Some((sc, sr, ec, er));
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn selection(&self) -> Option<(usize, usize, usize, usize)> {
        self.selection
    }

    /// 提取选区文本（屏幕坐标 → grid，行间 \n）。
    /// 行尾补的空格去掉（对齐 myssh-wails 的清理规则），宽字符第二格跳过。
    pub fn selection_text(&self) -> Option<String> {
        let (sc, sr, ec, er) = self.selection?;
        let grid = self.term.grid();
        let offset = grid.display_offset();
        let mut lines: Vec<String> = Vec::new();
        for row in sr..=er.min(self.size.rows.saturating_sub(1)) {
            let line = Line(row as i32) - (offset as i32);
            // 防御：滚动偏移导致 line 出界时跳过（正常无滚动 offset=0 不会发生）
            if line.0 < 0 || line.0 >= self.size.rows as i32 {
                continue;
            }
            let (c0, c1) = if row == sr && row == er {
                (sc, ec)
            } else if row == sr {
                (sc, self.size.cols.saturating_sub(1))
            } else if row == er {
                (0, ec)
            } else {
                (0, self.size.cols.saturating_sub(1))
            };
            let mut s = String::new();
            for col in c0..=c1.min(self.size.cols.saturating_sub(1)) {
                let cell = &grid[Point::new(line, Column(col))];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                s.push(cell.c);
            }
            lines.push(s.trim_end().to_string());
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    /// 粘贴用的字节。shell 开了 bracketed paste 时包起来：
    /// 这样多行内容不会在粘贴瞬间被逐行当命令执行。
    pub fn paste_bytes(&self, text: &str) -> Vec<u8> {
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            format!("\x1b[200~{text}\x1b[201~").into_bytes()
        } else {
            text.as_bytes().to_vec()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Terminal {
        /// 测试用：按屏幕行 dump 文本（row 0 = 屏幕顶部）。
        fn screen_rows(&self) -> Vec<String> {
            let cs = self.cells();
            (0..self.rows())
                .map(|r| {
                    cs.iter()
                        .filter(|c| c.row == r)
                        .map(|c| c.ch)
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                })
                .collect()
        }
    }

    /// Line(0) 是屏幕顶部：hello 在 row 0、world 在 row 1。
    #[test]
    fn selection_text_roundtrip() {
        let mut t = Terminal::new(20, 5);
        t.feed(b"hello\r\nworld\r\n");
        let rows = t.screen_rows();
        assert_eq!(rows.get(0).map(String::as_str), Some("hello"));
        assert_eq!(rows.get(1).map(String::as_str), Some("world"));
        t.set_selection(0, 0, 4, 1);
        assert_eq!(t.selection_text().as_deref(), Some("hello\nworld"));
    }

    /// 反向拖选（终点在起点上方）应规整成正序。
    #[test]
    fn selection_normalizes_reverse_drag() {
        let mut t = Terminal::new(20, 5);
        t.feed(b"hello\r\nworld\r\n");
        t.set_selection(4, 1, 0, 0);
        assert_eq!(t.selection_text().as_deref(), Some("hello\nworld"));
    }

    /// 全空选区抽不出内容，应返回 None 而不是一串空白。
    #[test]
    fn blank_selection_is_none() {
        let mut t = Terminal::new(20, 5);
        t.feed(b"\r\n\r\n\r\n");
        t.set_selection(0, 0, 19, 1);
        assert_eq!(t.selection_text(), None);
    }

    /// 行尾补齐的空格不该被复制出去。
    #[test]
    fn trailing_spaces_trimmed() {
        let mut t = Terminal::new(20, 5);
        t.feed(b"ab\r\n");
        t.set_selection(0, 0, 19, 0);
        assert_eq!(t.selection_text().as_deref(), Some("ab"));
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
