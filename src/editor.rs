//! 代码编辑器控件：行号 + 语法高亮 + 可编辑 + 跳转 + 大文件虚拟渲染。

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::epaint::text::Row;
use eframe::egui::text::{CCursor, LayoutJob, TextFormat};
use eframe::egui::{
    self, pos2, Color32, FontId, Galley, Key, Modifiers, Rect, ScrollArea, Sense, TextEdit, Ui,
    Vec2,
};
use unicode_width::UnicodeWidthChar as _;

use crate::syntax::{Highlighter, LineSpans};
use crate::theme;

/// 超过这个大小就不再用 TextEdit 全量排版，改走只读虚拟渲染。
pub const LARGE_FILE_BYTES: usize = 1024 * 1024;
/// 超过这个行数同样按大文件处理。
pub const LARGE_FILE_LINES: usize = 20_000;
/// 超过这个大小直接拒绝打开，避免把内存吃光。
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
/// 同时打开的标签上限。
pub const MAX_TABS: usize = 40;
/// 选词高亮的选区长度上限（字符数）。超过这个长度通常是整段代码，标出来没意义。
const MAX_TERM_CHARS: usize = 64;

/// 一段高亮：字节范围 + 底色。
type Seg = (usize, usize, Color32);

/// 外部发起的一次文本编辑（用于插入日志块、替换等）。
pub struct PendingEdit {
    /// 替换的字节范围；None 表示在光标处插入。
    pub range: Option<(usize, usize)>,
    pub insert: String,
    /// 编辑完成后光标所在的字节偏移。
    pub caret: Option<usize>,
}

pub struct OpenFile {
    pub path: PathBuf,
    pub text: String,
    pub dirty: bool,
    pub line: usize,
    pub col: usize,
    /// 待跳转的字符偏移（来自搜索结果）
    pub pending_jump: Option<usize>,
    /// 跳转时不要把焦点从别的控件（比如查找框）抢过来
    pub jump_without_focus: bool,
    /// 外部发起的编辑
    pub pending_edit: Option<PendingEdit>,
    /// 外部请求的选区（字节范围）。写进 TextEdit 状态，效果和鼠标拖选一样，
    /// 因此会照常触发选词高亮。
    pub pending_select: Option<(usize, usize)>,
    /// 快捷键层排过来的跨行块操作（整行上下移动）。
    /// 编辑器在 `show` 里取走它，和键盘直接按下的那几种走同一条路。
    pub pending_block: Option<BlockCmd>,
    /// 块编辑做完要让视口跟上光标。
    ///
    /// TextEdit 只在自己改了正文或选区时才自动滚；跨行块编辑是在它之前直接改的
    /// `file.text`，它看不到这次改动，末行回车后新行就会掉在视口外面。
    pub scroll_to_cursor: bool,
    /// 正生效的列块（Notepad++ 式矩形选区），None 就是普通选区。
    pub column: Option<ColumnBlock>,
    /// 快捷键层排过来的「把当前选区折成列块」。
    pub pending_column: bool,
    /// 大文件：只读虚拟渲染
    pub large: bool,
    /// 每行起始字节偏移，大文件模式下按需切片
    line_offsets: Vec<usize>,
    /// 查找匹配（全局字节范围），用于高亮。用 Arc 共享，避免每帧深拷贝。
    pub matches: Arc<Vec<(usize, usize)>>,
    pub current_match: Option<usize>,
    /// 选词高亮：当前选中的词在全文里的所有出现（字节范围）。
    pub occurrences: Arc<Vec<(usize, usize)>>,
    /// SQL 里报错的那几条语句（字节范围）。执行结果回来时才写，跟查找无关。
    pub sql_errors: Arc<Vec<(usize, usize)>>,
    /// 本文件按 SQL 对待：`Ctrl+Enter` 没选中也没块时可以整文件执行。
    /// 打开 `.sql` 自动为真，其他文件在「数据库」菜单里手动开。
    pub sql_mode: bool,
    /// 上一次高亮用的 `(词, 是否整词)`；选区没变就不重扫全文。
    occurrence_term: Option<(String, bool)>,
    pub bytes_len: usize,
    /// 当前光标字节偏移，供外部插入使用
    pub caret_byte: usize,
    /// 当前选中的文本（没有选区就是空串）。
    /// 用于 `Ctrl+F` 时自动把选中的词填进查找框。
    pub selection: String,
    /// 选区的字节范围，没有选区就是 None。
    /// `selection` 只是给人看的文本，拿去定位会撞上重复片段；执行 SQL 要的是范围。
    pub selection_range: Option<(usize, usize)>,
    /// 最近一次加载/保存时的修改时间，用于外部改动检测
    pub mtime: Option<std::time::SystemTime>,
    /// 上次打开/保存时的内容指纹。`dirty` 按它算，撤销回原样后标记会自己消失。
    saved_hash: u64,
}

impl OpenFile {
    /// 扩展名算不算 SQL（大小写都认，`.SQL` / `.sql` 一样）。
    pub fn is_sql_path(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sql"))
    }

    pub fn new(path: PathBuf, text: String) -> Self {
        let bytes_len = text.len();
        let line_offsets = compute_line_offsets(&text);
        let large = bytes_len > LARGE_FILE_BYTES || line_offsets.len() > LARGE_FILE_LINES;
        let saved_hash = text_hash(&text);
        let sql_mode = Self::is_sql_path(&path);
        Self {
            path,
            text,
            dirty: false,
            line: 1,
            col: 1,
            pending_jump: None,
            jump_without_focus: false,
            pending_edit: None,
            pending_select: None,
            pending_block: None,
            scroll_to_cursor: false,
            column: None,
            pending_column: false,
            large,
            line_offsets,
            matches: Arc::new(Vec::new()),
            current_match: None,
            occurrences: Arc::new(Vec::new()),
            sql_errors: Arc::new(Vec::new()),
            sql_mode,
            occurrence_term: None,
            bytes_len,
            caret_byte: 0,
            selection: String::new(),
            selection_range: None,
            mtime: None,
            saved_hash,
        }
    }

    /// 按「当前内容是否和上次打开/保存时一致」重算 `dirty`。
    /// 撤销回原样、替换 0 处这类操作虽然会触发 TextEdit 的 changed，
    /// 但文件其实没变，不该继续挂着未保存标记。
    pub fn refresh_dirty(&mut self) {
        self.dirty = text_hash(&self.text) != self.saved_hash;
    }

    /// 落盘成功后调用：记下新内容，清掉未保存标记。
    pub fn mark_saved(&mut self) {
        self.saved_hash = text_hash(&self.text);
        self.dirty = false;
    }

    pub fn line_count(&self) -> usize {
        self.line_offsets.len()
    }

    /// 重新计算行索引（文本变化后调用）。
    pub fn reindex(&mut self) {
        self.line_offsets = compute_line_offsets(&self.text);
        self.bytes_len = self.text.len();
        // 文本一动，所有字节偏移的旧匹配立刻作废，下一帧按新选区重算
        self.occurrences = Arc::new(Vec::new());
        self.occurrence_term = None;
    }

    pub fn line_text(&self, index: usize) -> &str {
        let Some(&start) = self.line_offsets.get(index) else {
            return "";
        };
        let end = self
            .line_offsets
            .get(index + 1)
            .copied()
            .unwrap_or(self.text.len());
        self.text[start..end].trim_end_matches(['\r', '\n'])
    }

    /// 字节偏移 -> 行号（0 基）
    pub fn line_of_byte(&self, byte: usize) -> usize {
        match self.line_offsets.binary_search(&byte) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }

    /// 应用一次外部编辑，返回是否成功。
    pub fn apply_edit(&mut self, edit: PendingEdit) {
        let (start, end) = match edit.range {
            Some((a, b)) => (a.min(self.text.len()), b.min(self.text.len())),
            None => (
                self.caret_byte.min(self.text.len()),
                self.caret_byte.min(self.text.len()),
            ),
        };
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        self.text.replace_range(start..end, &edit.insert);
        self.reindex();
        self.refresh_dirty();
        // 外部改了正文，矩形对不上了：列块是按行列坐标记的，插一段进去全都错位
        self.column = None;
        self.matches = Arc::new(Vec::new());
        self.current_match = None;
        // 块头回写 `[待执行]`→`[失败]` 会让后面所有字节前移，红底得跟着挪，
        // 不然下一次打开文件它就骑在别的语句上了
        if !self.sql_errors.is_empty() {
            let moved = shift_marks(&self.sql_errors, start, end, edit.insert.len());
            self.sql_errors = Arc::new(moved);
        }
        if let Some(caret) = edit.caret {
            let caret = caret.min(self.text.len());
            self.caret_byte = caret;
            self.pending_jump = Some(caret);
        }
    }
}

/// 文本改了一段，标错的区间跟着挪。
///
/// 整段在改动之前的原样留下，整段在之后的按增量平移，改动穿过的那条丢掉——
/// 那片红说的是老句子，挂到新文本上只会指错地方。
fn shift_marks(
    ranges: &[(usize, usize)],
    start: usize,
    end: usize,
    insert_len: usize,
) -> Vec<(usize, usize)> {
    let delta = insert_len as i64 - (end - start) as i64;
    ranges
        .iter()
        .filter_map(|&(a, b)| {
            if b <= start {
                Some((a, b))
            } else if a >= end {
                Some(((a as i64 + delta) as usize, (b as i64 + delta) as usize))
            } else {
                None
            }
        })
        .collect()
}

/// 内容指纹。只用来和「上次保存的内容」比较，碰撞概率可以忽略。
fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

pub fn compute_line_offsets(text: &str) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(text.len() / 32 + 1);
    offsets.push(0);
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            offsets.push(i + 1);
        }
    }
    offsets
}

// ---------------------------------------------------------------------------
// 跨行块编辑：Tab 缩进 / 回车续缩进 / Ctrl+D 复制行 / Alt+Shift+↑↓ 移动整行
// ---------------------------------------------------------------------------

/// Tab 按一下补这么多空格。不做「探测文件缩进风格」：手敲的人要的是每按一次动一格。
const INDENT_UNIT: &str = "    ";

/// 字节位置 -> 所在行的行首。
fn line_start_at(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    text[..byte].rfind('\n').map_or(0, |i| i + 1)
}

/// 字节位置 -> 所在行的行尾（不含换行，含可能存在的 `\r`）。
fn line_end_at(text: &str, byte: usize) -> usize {
    let start = line_start_at(text, byte);
    match text[start..].find('\n') {
        Some(i) => start + i,
        None => text.len(),
    }
}

/// 字节位置所在行的 `(行首, 连换行一起的行尾)`。
fn line_span(text: &str, byte: usize) -> (usize, usize) {
    let start = line_start_at(text, byte);
    let end = match text[start..].find('\n') {
        Some(i) => start + i + 1,
        None => text.len(),
    };
    (start, end)
}

/// 去掉行尾换行后的内容。
fn line_body(slice: &str) -> &str {
    slice.trim_end_matches(['\r', '\n'])
}

/// 行首那段缩进。
fn indent_of(line: &str) -> &str {
    let kept = line.trim_start_matches([' ', '\t']);
    &line[..line.len() - kept.len()]
}

/// 这一行的行尾用的是哪种换行符。CRLF 的文件里插裸 `\n` 会混出两种行尾。
fn eol_at(text: &str, byte: usize) -> &'static str {
    let end = line_end_at(text, byte);
    if end > 0 && text.as_bytes()[end - 1] == b'\r' {
        "\r\n"
    } else {
        "\n"
    }
}

/// 一次跨行编辑的改动清单：`(旧起, 旧止, 换上什么)`，按位置升序且互不重叠。
///
/// 新文本和「旧字节 -> 新字节」都从这一张表算出来，选区才不会和正文错位——
/// 缩进是按行逐条改的，一条一条手动推位移太容易漏。
struct BlockEdits {
    items: Vec<(usize, usize, String)>,
}

impl BlockEdits {
    fn push(&mut self, at: usize, len: usize, insert: String) {
        self.items.push((at, at + len, insert));
    }

    /// 旧字节偏移换算到新文本。落在被改动那一段里的贴到改动尾部：
    /// 光标不会被夹进刚插进去的缩进中间。
    fn map(&self, old: usize) -> usize {
        let mut delta: isize = 0;
        for &(start, end, ref insert) in &self.items {
            if old < start {
                break;
            }
            let after = delta + insert.len() as isize - (end - start) as isize;
            if old <= end {
                return (end as isize + after).max(0) as usize;
            }
            delta = after;
        }
        (old as isize + delta).max(0) as usize
    }

    fn render(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut pos = 0;
        for (start, end, insert) in &self.items {
            out.push_str(&text[pos..*start]);
            out.push_str(insert);
            pos = *end;
        }
        out.push_str(&text[pos..]);
        out
    }

    /// 跑完这一轮。没有实际改动就返回 None，别把干净文件标成已修改。
    fn finish(self, text: &str, a: usize, b: usize) -> Option<(String, usize, usize)> {
        if self.items.is_empty() {
            return None;
        }
        let out = self.render(text);
        let (na, nb) = (self.map(a).min(out.len()), self.map(b).min(out.len()));
        Some((out, na, nb))
    }

    /// 选区覆盖到的那些行的行首（升序）。
    ///
    /// 选区尾正好落在下一行行首时不算那一行——那是「把上一行连换行一起选了」，
    /// 带上它下次缩进会莫名多缩一行。空选区就按光标那一行算。
    fn covered_starts(text: &str, a: usize, b: usize) -> Vec<usize> {
        let (lo, hi) = (a.min(b), a.max(b));
        let probe = if hi > lo && hi == line_start_at(text, hi) {
            hi - 1
        } else {
            hi
        };
        let until = line_start_at(text, probe);
        let mut out = Vec::new();
        let mut pos = line_start_at(text, lo);
        while pos <= until {
            out.push(pos);
            match text[pos..].find('\n') {
                Some(i) => pos += i + 1,
                None => break,
            }
        }
        out
    }
}

/// 行首能脱掉多少：一个制表符，或最多四格空格。
fn indent_cut(line: &str) -> usize {
    match line.chars().next() {
        Some('\t') => 1,
        Some(' ') => line
            .bytes()
            .take_while(|b| *b == b' ')
            .count()
            .min(INDENT_UNIT.len()),
        _ => 0,
    }
}

/// Tab：有选区时给盖到的每一行行首补一段缩进，选区跟着一起变宽；
/// 没有选区时就在光标处插一段缩进。
///
/// 空光标不能按「缩进当前行」处理：光标在行中间（比如刚敲完 `let x = `）按 Tab，
/// 行首凭空多出四个空格，光标和正文的相对位置全乱了。
fn indent_block(text: &str, a: usize, b: usize) -> Option<(String, usize, usize)> {
    let mut edits = BlockEdits { items: Vec::new() };
    if a == b {
        let at = a.min(text.len());
        edits.push(at, 0, INDENT_UNIT.to_string());
        return edits.finish(text, a, b);
    }
    for start in BlockEdits::covered_starts(text, a, b) {
        edits.push(start, 0, INDENT_UNIT.to_string());
    }
    edits.finish(text, a, b)
}

/// Shift+Tab：每一行退一格缩进，本来就没缩进的行不动。整段都没得退就不动文本。
fn outdent_block(text: &str, a: usize, b: usize) -> Option<(String, usize, usize)> {
    let mut edits = BlockEdits { items: Vec::new() };
    for start in BlockEdits::covered_starts(text, a, b) {
        let cut = indent_cut(&text[start..]);
        if cut > 0 {
            edits.push(start, cut, String::new());
        }
    }
    edits.finish(text, a, b)
}

/// 回车：先删掉选区，再换行并接上这一行原有的缩进。
fn newline_keep_indent(text: &str, a: usize, b: usize) -> Option<(String, usize, usize)> {
    let lo = a.min(b);
    let hi = a.max(b);
    let (start, end) = (line_start_at(text, lo), line_end_at(text, lo));
    let mut insert = eol_at(text, lo).to_string();
    insert.push_str(indent_of(&text[start..end]));
    let mut edits = BlockEdits { items: Vec::new() };
    edits.push(lo, hi - lo, insert);
    edits.finish(text, a, b)
}

/// Ctrl+D：把选区盖到的那几行在原位下面再复制一份，光标停到新那份上。
fn duplicate_lines(text: &str, a: usize, b: usize) -> Option<(String, usize, usize)> {
    let starts = BlockEdits::covered_starts(text, a, b);
    let from = *starts.first()?;
    let (_, to) = line_span(text, *starts.last()?);
    let mut insert = text[from..to].to_string();
    if insert.is_empty() {
        return None;
    }
    if !insert.ends_with('\n') {
        // 复制的是没有换行结尾的最后一行：先给上面那条补上，别让两行粘成一行
        insert = format!("{}{insert}", eol_at(text, from));
    }
    let out = format!("{}{insert}{}", &text[..to], &text[to..]);
    // 复制出来的那一份才是现在的「当前行」，选区整体后移一段长度
    let shift = insert.len();
    let (na, nb) = (
        (a + shift).min(out.len()),
        (b + shift).min(out.len()),
    );
    Some((out, na, nb))
}

/// Alt+Shift+↑/↓：把选区盖到的整段和紧挨着它的那一行换个位置，选区跟着一起走。
fn move_lines(text: &str, a: usize, b: usize, down: bool) -> Option<(String, usize, usize)> {
    let starts = BlockEdits::covered_starts(text, a, b);
    let from = *starts.first()?;
    let (_, block_end) = line_span(text, *starts.last()?);
    let eol = eol_at(text, from);
    let block = line_body(&text[from..block_end]);

    // 换行只在「原来那一段本来就有换行结尾」时补，末尾没有换行的文件继续保持没有
    let (out, new_from) = if down {
        if block_end >= text.len() {
            return None;
        }
        let (ns, ne) = line_span(text, block_end);
        let next = line_body(&text[ns..ne]);
        let tail = if text[from..ne].ends_with('\n') { eol } else { "" };
        (
            format!(
                "{}{next}{eol}{block}{tail}{}",
                &text[..from],
                &text[ne..],
            ),
            from + next.len() + eol.len(),
        )
    } else {
        if from == 0 {
            return None;
        }
        let (ns, _) = line_span(text, from - 1);
        let prev = line_body(&text[ns..from]);
        let tail = if text[ns..block_end].ends_with('\n') { eol } else { "" };
        (
            format!(
                "{}{block}{eol}{prev}{tail}{}",
                &text[..ns],
                &text[block_end..],
            ),
            ns,
        )
    };
    // 光标在这段里的横向位置不变，整段跟着搬
    let off = |old: usize| (new_from + (old.min(block_end).max(from) - from)).min(out.len());
    let (na, nb) = (off(a), off(b));
    Some((out, na, nb))
}

/// 摘走一次按键，修饰键要完全对得上才认。
///
/// egui 的 `consume_key` 走的是「宽松吻合」：pattern 里的 Shift/Alt 只做下限，
/// 所以 `NONE` 会连 Ctrl+Tab 一起认下，`ALT` 会连 Alt+Shift+↑ 一起认下。
/// 放在正文里，按 Ctrl+Tab 就顺带把整段缩进了——这几个键得按原样比。
fn take_key(i: &mut egui::InputState, mods: Modifiers, key: Key) -> bool {
    let mut hit = false;
    i.events.retain(|event| {
        let same = matches!(
            event,
            egui::Event::Key { key: k, pressed: true, modifiers: m, .. }
                if *k == key && m.matches_exact(mods)
        );
        hit |= same;
        !same
    });
    hit
}

/// 编辑器自己认下的那几种键。
///
/// Tab 和回车属于打字这一层，进了可配置快捷键表反而会在单行输入框里把键吃掉，所以
/// 留在编辑器里写死；整行上下移动走 `keymap`（`Alt+Shift+↑/↓`），命中后排进
/// `OpenFile::pending_block`，用户想换键在快捷键设置里改。
fn block_key(ui: &mut Ui) -> Option<BlockCmd> {
    ui.input_mut(|i| {
        [
            (BlockCmd::Indent, take_key(i, Modifiers::NONE, Key::Tab)),
            (BlockCmd::Outdent, take_key(i, Modifiers::SHIFT, Key::Tab)),
            (BlockCmd::Newline, take_key(i, Modifiers::NONE, Key::Enter)),
            (BlockCmd::Duplicate, take_key(i, Modifiers::CTRL, Key::D)),
        ]
        .into_iter()
        .find_map(|(cmd, hit)| hit.then_some(cmd))
    })
}

/// 摘走跨行块编辑的按键，并在编辑器确实拿到焦点时才动手。
///
/// 顺序和查找框一样：必须在 `ui.add(TextEdit)` 之前。TextEdit 自己认 Tab（插一个
/// 制表符）也认 Enter（插一个裸换行），晚一步正文就已经被它改过了。
fn block_keys(ui: &mut Ui, file: &mut OpenFile, edit_id: egui::Id) -> bool {
    // 快捷键层排来的动作当场取走：正文没聚焦时这一击就该作废，
    // 攒到下一帧会变成「焦点一回正文就莫名动了整段」。
    let queued = file.pending_block.take();
    // 先确认有 state：首帧 TextEdit 还没写过状态，那时把键摘走等于吞掉一次按键
    let Some(range) = TextEdit::load_state(ui.ctx(), edit_id)
        .and_then(|state| state.cursor.char_range())
    else {
        return false;
    };
    if !ui.memory(|m| m.has_focus(edit_id)) {
        return false;
    }
    let Some(cmd) = queued.or_else(|| block_key(ui)) else {
        return false;
    };
    // 输入法组字途中这几个键是给输入法用的（选候选、确认）。摘走是为了不让 TextEdit
    // 顺手往正文里插个制表符，但块编辑本身这一帧不做。
    if crate::ime::composing(ui) {
        return false;
    }

    // 光标位置在 egui 那边数的是字符，正文切片要的是字节
    let anchor = char_to_byte(&file.text, range.secondary.index.0);
    let primary = char_to_byte(&file.text, range.primary.index.0);
    let text = &file.text;
    let done = match cmd {
        BlockCmd::Indent => indent_block(text, anchor, primary),
        BlockCmd::Outdent => outdent_block(text, anchor, primary),
        BlockCmd::Newline => newline_keep_indent(text, anchor, primary),
        BlockCmd::Duplicate => duplicate_lines(text, anchor, primary),
        BlockCmd::Up => move_lines(text, anchor, primary, false),
        BlockCmd::Down => move_lines(text, anchor, primary, true),
    };
    match done {
        Some((next, a, b)) => {
            apply_block(ui, file, edit_id, next, a, b);
            true
        }
        // 键已经摘走了：文件边缘处的 Alt+Shift+↑ 不该顺手变成别的什么
        None => false,
    }
}

/// 一次跨行块编辑。
///
/// 前四种是编辑器自己认的键，后两种由 `app.rs` 从快捷键表排过来（见
/// [`OpenFile::pending_block`]）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BlockCmd {
    Indent,
    Outdent,
    Newline,
    Duplicate,
    Up,
    Down,
}

/// 把一次跨行编辑落到正文和 TextEdit 状态上。
///
/// 只写光标，不走 `pending_jump`：那条会把视图滚到目标行，而块编辑完光标本来就在
/// 结果处，滚一下只是白抖一下（`apply_edit` 走那条是因为外部插入点在别处）。
fn apply_block(
    ui: &mut Ui,
    file: &mut OpenFile,
    edit_id: egui::Id,
    text: String,
    anchor: usize,
    primary: usize,
) {
    file.text = text;
    file.reindex();
    file.refresh_dirty();
    file.scroll_to_cursor = true;
    let anchor = anchor.min(file.text.len());
    let primary = primary.min(file.text.len());
    let chars = |byte: usize| byte_to_char_index(&file.text, byte);

    file.caret_byte = primary;
    let (line, col) = char_index_to_pos(&file.text, chars(primary));
    file.line = line;
    file.col = col;
    // 选区同步给外面用：`Ctrl+F` 预填、`Ctrl+Enter` 取执行范围都读它
    if anchor == primary {
        file.selection.clear();
        file.selection_range = None;
    } else {
        let (lo, hi) = (anchor.min(primary), anchor.max(primary));
        file.selection = file.text[lo..hi].to_string();
        file.selection_range = Some((lo, hi));
    }

    if let Some(mut state) = TextEdit::load_state(ui.ctx(), edit_id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                CCursor::new(chars(primary)),
                CCursor::new(chars(anchor)),
            )));
        state.store(ui.ctx(), edit_id);
    }
    // 块编辑是按一整段线性文本改的，和列块那套矩形口径对不上；退出去重选更干净
    file.column = None;
}

// ---------------------------------------------------------------------------
// 列块：Notepad++ 式的矩形选区，一次编辑同时落到覆盖的每一行
// ---------------------------------------------------------------------------

/// 一个字符占几个显示格。口径和 `append_piece` 的补白一致：双宽两格，其余一格。
fn cell_of(ch: char) -> usize {
    if is_wide(ch) {
        2
    } else {
        1
    }
}

fn cells_of(text: &str) -> usize {
    text.chars().map(cell_of).sum()
}

/// 字节位置 -> 在这一行里的显示列。
fn cell_at_byte(line: &str, byte: usize) -> usize {
    cells_of(&line[..snap_down(line, byte)])
}

/// 显示列 -> 区间的右边界；列落在字符中间时往后贴。
fn byte_at_cell(line: &str, cell: usize) -> usize {
    let mut used = 0usize;
    for (i, ch) in line.char_indices() {
        let w = cell_of(ch);
        if cell <= used {
            return i;
        }
        if cell < used + w {
            return i + ch.len_utf8();
        }
        used += w;
    }
    line.len()
}

/// 显示列 -> 区间的左边界；列落在字符中间时往前贴。
///
/// 左右各贴一边，中间那个双宽字符就整个被圈进来：只按一种贴法的话，切中文列块
/// 会切出空区间（`byte_at_cell(1) == byte_at_cell(2)`），删不下去也画不出来。
fn byte_before_cell(line: &str, cell: usize) -> usize {
    let mut used = 0usize;
    for (i, ch) in line.char_indices() {
        let w = cell_of(ch);
        if cell < used + w {
            return i;
        }
        used += w;
    }
    line.len()
}

/// 第 `i` 行的正文（不含行尾换行）。
fn line_slice<'a>(text: &'a str, line_starts: &[usize], i: usize) -> &'a str {
    let Some(&start) = line_starts.get(i) else {
        return "";
    };
    let end = line_starts.get(i + 1).copied().unwrap_or(text.len());
    text[start..end].trim_end_matches(['\r', '\n'])
}

/// 字节位置 -> 行号（0 基）。
fn line_of(line_starts: &[usize], byte: usize) -> usize {
    match line_starts.binary_search(&byte) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    }
}

/// 列块里的一次编辑。
#[derive(Clone, Copy)]
enum ColumnOp<'a> {
    /// 打字、粘贴、输入法上屏
    Insert(&'a str),
    /// 剪切：只删圈住的那一段，竖线状态下什么都不删
    Cut,
    /// 退格：有区间就删区间，没有就删左边那一格
    Backspace,
    /// `Delete`：同上，没有区间时删右边那一格
    Delete,
}

/// Notepad++ 式的列块：矩形选区 + 每行一个插入点。
///
/// 之所以自己记一份而不是问 TextEdit：egui 的 `CCursorRange` 只有 primary、
/// secondary 两个下标，天生是一根光标，摆不出「四行同时打字」。这里改成记住
/// 一个矩形，每一击按行拆开自己分发，光标那根竖线仍然只画在焦点行上。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColumnBlock {
    /// 覆盖的逻辑行，闭区间（0 基）
    lines: (usize, usize),
    /// 覆盖的显示列，半开区间 `[起, 止)`；相等就表示只剩一条竖线
    cells: (usize, usize),
    /// 行列显示、光标绘制以这一行为准
    focus_line: usize,
    /// 建块时光标的字符下标。TextEdit 报回来的 primary 一旦不等于它，
    /// 说明用户改用别的方式挪了光标（点击、方向键、回车），列块当场作废。
    caret_char: usize,
}

impl ColumnBlock {
    /// 把一次线性选区折成矩形：两端各当一个角，行、列都取并集。
    ///
    /// 至少跨两行才算列块——单行的矩形和普通选区一模一样，留着它只会让打字
    /// 绕远路。选区尾正好落在下一行行首时不算那一行（同 `BlockEdits::covered_starts`）。
    fn folded(text: &str, line_starts: &[usize], anchor: usize, primary: usize) -> Option<Self> {
        let (lo, hi) = (anchor.min(primary), anchor.max(primary));
        if lo == hi {
            return None;
        }
        let probe = if hi == line_start_at(text, hi) { hi - 1 } else { hi };
        let (la, lb) = (line_of(line_starts, lo), line_of(line_starts, probe));
        if la == lb {
            return None;
        }
        let ca = cell_at_byte(line_slice(text, line_starts, la), lo - line_starts[la]);
        let cb = cell_at_byte(line_slice(text, line_starts, lb), probe - line_starts[lb]);
        let (cells, lines) = ((ca.min(cb), ca.max(cb)), (la, lb));
        // 光标跟着 primary 走，但必须夹回矩形里面：选区尾压在下一行行首时
        // primary 落在第 3 行，列块只圈住前两行，那一行没得插入点
        let fl = line_of(line_starts, primary).clamp(lines.0, lines.1);
        let body = line_slice(text, line_starts, fl);
        let cell =
            cell_at_byte(body, primary.saturating_sub(line_starts[fl])).clamp(cells.0, cells.1);
        let caret = line_starts[fl] + byte_at_cell(body, cell);
        Some(Self {
            lines,
            cells,
            focus_line: fl,
            caret_char: byte_to_char_index(text, caret),
        })
    }

    /// 列块在每一行上圈出的字节区间，`(起, 止)` 升序；没有内容的行跳过。
    fn spans(&self, text: &str, line_starts: &[usize]) -> Vec<(usize, usize)> {
        self.row_ranges(text, line_starts, self.cells.0, self.cells.1)
    }

    /// 画底色用的区间。竖线状态（`cells` 相等）没有区间，就点亮右边那一格，
    /// 到底了再点亮左边那一格：不然编辑到一半屏幕上什么都不剩。
    fn paint_spans(&self, text: &str, line_starts: &[usize]) -> Vec<(usize, usize)> {
        if self.cells.0 != self.cells.1 {
            return self.spans(text, line_starts);
        }
        let at = self.cells.0;
        let mut out = Vec::new();
        for i in self.lines.0..=self.last_line(line_starts) {
            let start = line_starts[i];
            let body = line_slice(text, line_starts, i);
            let here = byte_at_cell(body, at);
            let (a, b) = if here < body.len() {
                (here, byte_at_cell(body, at + 1))
            } else {
                (byte_before_cell(body, at.saturating_sub(1)), here)
            };
            if b > a {
                out.push((start + a, start + b));
            }
        }
        out
    }

    fn last_line(&self, line_starts: &[usize]) -> usize {
        self.lines.1.min(line_starts.len().saturating_sub(1))
    }

    fn row_ranges(
        &self,
        text: &str,
        line_starts: &[usize],
        from: usize,
        to: usize,
    ) -> Vec<(usize, usize)> {
        (self.lines.0..=self.last_line(line_starts))
            .filter_map(|i| {
                let body = line_slice(text, line_starts, i);
                let (a, b) = (
                    byte_before_cell(body, from),
                    byte_at_cell(body, to.max(from)),
                );
                (b > a).then(|| (line_starts[i] + a, line_starts[i] + b))
            })
            .collect()
    }
}

/// 把一次编辑按行铺到列块上，返回新正文和新块。
///
/// 比列块起点还短的行先补空格顶到那一列：不补的话这些行的内容会贴到行尾，
/// 一下错开好几格，而列块要的就是对齐。删除不补（没东西可删就跳过那一行）。
/// 编辑完矩形收成一条竖线，停在改完的位置，接着敲第二下就在竖线上继续。
fn column_edit(
    text: &str,
    line_starts: &[usize],
    block: &ColumnBlock,
    op: ColumnOp<'_>,
) -> Option<(String, ColumnBlock)> {
    let (from, to) = if block.cells.1 > block.cells.0 {
        block.cells
    } else {
        match op {
            ColumnOp::Insert(_) | ColumnOp::Cut => block.cells,
            ColumnOp::Backspace => (block.cells.0.saturating_sub(1), block.cells.0),
            ColumnOp::Delete => (block.cells.0, block.cells.0 + 1),
        }
    };
    let piece = match op {
        ColumnOp::Insert(s) => s,
        _ => "",
    };

    let mut edits = BlockEdits { items: Vec::new() };
    for i in block.lines.0..=block.last_line(line_starts) {
        let body = line_slice(text, line_starts, i);
        let (a, b) = (byte_before_cell(body, from), byte_at_cell(body, to));
        let pad = if piece.is_empty() {
            0
        } else {
            from.saturating_sub(cells_of(body))
        };
        // 竖线状态下 a==b 是常态（那是纯插入，不是删除），只有「既没得删又没得补」才跳过
        if piece.is_empty() && a == b {
            continue;
        }
        let insert = if pad == 0 {
            piece.to_string()
        } else {
            format!("{}{piece}", " ".repeat(pad))
        };
        edits.push(line_starts[i] + a, b - a, insert);
    }
    if edits.items.is_empty() {
        return None;
    }

    let out = edits.render(text);
    let starts = compute_line_offsets(&out);
    let caret = edits
        .map(char_to_byte(text, block.caret_char))
        .min(out.len());
    let fl = block.focus_line.min(starts.len().saturating_sub(1));
    let body = line_slice(&out, &starts, fl);
    let cell = cell_at_byte(body, caret.saturating_sub(starts[fl]));
    let mut next = *block;
    next.focus_line = fl;
    next.cells = (cell, cell);
    next.caret_char = byte_to_char_index(&out, caret);
    Some((out, next))
}

/// 列块模式下这一帧摘到的输入。
#[derive(Default)]
struct ColumnInput {
    /// 打字、粘贴、输入法上屏拼起来的一段
    text: String,
    backspaces: usize,
    deletes: usize,
    /// `Ctrl+C` / `Ctrl+X`，剪贴板里放的是逐行拆出来的块内容
    copy: bool,
    cut: bool,
    /// 输入法这一帧在组字（有非空 preedit）
    composing: bool,
}

/// 摘走列块该接的输入。带换行的粘贴、组字中的输入法整段留给 TextEdit，不收。
///
/// 摘事件这件事必须赶在 `ui.add(TextEdit)` 之前：晚一步 egui 已经按它那一根光标
/// 改过正文了，等于「只改了焦点行」——正是列块要避免的错位。
/// 换行会把矩形打散（每行插进去一个换行，块覆盖的行数立刻对不上），preedit 那串
/// 拼音和配套的退格都是输入法在用，摘走等于吞掉用户敲的第一下——这两种当场退出列块。
fn take_column_input(ui: &mut Ui) -> ColumnInput {
    let mut got = ColumnInput::default();
    let (multiline, composing) = ui.input(|i| {
        i.events.iter().fold((false, false), |acc, ev| match ev {
            egui::Event::Paste(s) => (acc.0 || s.contains(['\n', '\r']), acc.1),
            egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                (acc.0, acc.1 || !text.is_empty())
            }
            _ => acc,
        })
    });
    got.composing = composing;
    if multiline || composing {
        return got;
    }
    ui.input_mut(|i| {
        i.events.retain(|ev| match ev {
            egui::Event::Text(s) => {
                let mine = s.chars().all(|c| !c.is_control() || c == '\t');
                if mine {
                    got.text.push_str(s);
                }
                !mine
            }
            egui::Event::Paste(s) => {
                got.text.push_str(s);
                false
            }
            egui::Event::Ime(egui::ImeEvent::Commit(s)) => {
                got.text.push_str(s);
                false
            }
            egui::Event::Key {
                key: k @ (Key::Backspace | Key::Delete),
                pressed: true,
                modifiers,
                ..
            } if modifiers.matches_exact(Modifiers::NONE)
                || modifiers.matches_exact(Modifiers::SHIFT)
                || modifiers.matches_exact(Modifiers::COMMAND) =>
            {
                if *k == Key::Backspace {
                    got.backspaces += 1;
                } else {
                    got.deletes += 1;
                }
                false
            }
            _ => true,
        });
    });
    // 复制/剪切要完全对得上修饰键，别让 Ctrl+Alt+C 之类误触
    ui.input_mut(|i| {
        got.copy = take_key(i, Modifiers::COMMAND, Key::C);
        got.cut = take_key(i, Modifiers::COMMAND, Key::X);
    });
    got
}

/// 这一帧有没有按 Esc（不带任何修饰键）。
fn esc_pressed(ui: &Ui) -> bool {
    ui.input(|i| {
        i.events.iter().any(|ev| {
            matches!(
                ev,
                egui::Event::Key {
                    key: Key::Escape,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.matches_exact(Modifiers::NONE)
            )
        })
    })
}

/// 列块每帧的入口：先看块还成不成立，再把这一帧的输入按行分发下去。
/// 返回是否改动了正文。
fn column_keys(ui: &mut Ui, file: &mut OpenFile, edit_id: egui::Id) -> bool {
    // 快捷键排下来的「把选区折成列块」：当场取走，攒到下一帧会变成
    // 「焦点一回来莫名多出个矩形」
    if std::mem::take(&mut file.pending_column) {
        return fold_column(ui, file, edit_id);
    }
    let Some(block) = file.column else {
        return false;
    };
    // Esc 主动退出。这一步必须排在焦点判定之前：egui 的 `Memory::begin_pass` 看到
    // 没带修饰键的 Esc 会先把焦点从正文摘掉，等这一帧跑到列块这儿已经查不到焦点了。
    // 只读不吃事件——焦点可能正在终端里，那一下 Esc 是 vim 的。
    if esc_pressed(ui) {
        file.column = None;
        return false;
    }
    // 焦点不在正文就别接了：这些键该归查找框、终端，而不是偷偷改文件
    if !ui.memory(|m| m.has_focus(edit_id)) {
        return false;
    }
    let range = TextEdit::load_state(ui.ctx(), edit_id).and_then(|s| s.cursor.char_range());
    let Some(range) = range else {
        file.column = None;
        return false;
    };
    // primary 挪了或选区又长了，都说明这一击是 egui 自己接的（点击、拖拽、方向键、
    // 全选），矩形当场作废，之后按普通选区走。
    if range.primary.index.0 != block.caret_char || !range.is_empty() {
        file.column = None;
        return false;
    }

    let mut got = take_column_input(ui);
    if got.composing {
        file.column = None;
        return false;
    }
    if got.copy && !got.cut {
        let lines = column_text(&file.text, &file.line_offsets, &block);
        ui.ctx().copy_text(lines);
        ui.ctx().request_repaint();
        return false;
    }

    let mut cur = block;
    let mut edited = false;
    for _ in 0..got.backspaces {
        match column_edit(&file.text, &file.line_offsets, &cur, ColumnOp::Backspace) {
            Some((text, next)) => {
                apply_column(ui, file, edit_id, text, next);
                cur = next;
                edited = true;
            }
            None => break,
        }
    }
    for _ in 0..got.deletes {
        match column_edit(&file.text, &file.line_offsets, &cur, ColumnOp::Delete) {
            Some((text, next)) => {
                apply_column(ui, file, edit_id, text, next);
                cur = next;
                edited = true;
            }
            None => break,
        }
    }
    if !got.text.is_empty() {
        let text = std::mem::take(&mut got.text);
        let op = ColumnOp::Insert(&text);
        if let Some((out, next)) = column_edit(&file.text, &file.line_offsets, &cur, op) {
            apply_column(ui, file, edit_id, out, next);
            cur = next;
            edited = true;
        }
    }
    if got.cut {
        let lines = column_text(&file.text, &file.line_offsets, &cur);
        if !lines.is_empty() {
            ui.ctx().copy_text(lines);
            let op = ColumnOp::Cut;
            if let Some((out, next)) = column_edit(&file.text, &file.line_offsets, &cur, op) {
                apply_column(ui, file, edit_id, out, next);
                edited = true;
            }
        }
    }
    if edited {
        ui.ctx().request_repaint();
    }
    edited
}

/// 列块逐行拆出来的文本（复制用）。每行一段，用 `\n` 串起来。
fn column_text(text: &str, line_starts: &[usize], block: &ColumnBlock) -> String {
    let mut out = String::new();
    for (i, (a, b)) in block
        .spans(text, line_starts)
        .into_iter()
        .enumerate()
    {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&text[a..b]);
    }
    out
}

/// 把当前线性选区折成列块。不改正文，只把 egui 那头的选区压回一根光标。
///
/// 压回是必要的：留着线性选区，一是屏幕上是「整段」的蓝底而不是矩形，
/// 二是下一击会被 TextEdit 当成替换选区整段删掉。
fn fold_column(ui: &mut Ui, file: &mut OpenFile, edit_id: egui::Id) -> bool {
    let Some(range) = TextEdit::load_state(ui.ctx(), edit_id).and_then(|s| s.cursor.char_range())
    else {
        return false;
    };
    if !ui.memory(|m| m.has_focus(edit_id)) {
        return false;
    }
    let anchor = char_to_byte(&file.text, range.secondary.index.0);
    let primary = char_to_byte(&file.text, range.primary.index.0);
    let Some(block) = ColumnBlock::folded(&file.text, &file.line_offsets, anchor, primary) else {
        return false;
    };
    file.column = Some(block);
    if let Some(mut state) = TextEdit::load_state(ui.ctx(), edit_id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(CCursor::new(
                block.caret_char,
            ))));
        state.store(ui.ctx(), edit_id);
    }
    ui.ctx().request_repaint();
    // 返回 false：正文一个字节都没动，别把干净文件标成已修改
    false
}

/// 列块改完正文之后，把行、列、光标、TextEdit 状态一起对齐。
fn apply_column(
    ui: &mut Ui,
    file: &mut OpenFile,
    edit_id: egui::Id,
    text: String,
    block: ColumnBlock,
) {
    file.text = text;
    file.reindex();
    file.refresh_dirty();
    file.scroll_to_cursor = true;
    file.column = Some(block);

    let caret = char_to_byte(&file.text, block.caret_char).min(file.text.len());
    file.caret_byte = caret;
    let (line, col) = char_index_to_pos(&file.text, block.caret_char);
    file.line = line;
    file.col = col;
    // 列块期间线性选区是不存在的：`Ctrl+F` 预填、`Ctrl+Enter` 取范围都按没选处理
    file.selection.clear();
    file.selection_range = None;

    if let Some(mut state) = TextEdit::load_state(ui.ctx(), edit_id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(CCursor::new(
                block.caret_char,
            ))));
        state.store(ui.ctx(), edit_id);
    }
}

pub struct EditorOutput {
    pub changed: bool,
}

fn char_index_to_pos(text: &str, char_idx: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut col = 1usize;
    for (i, ch) in text.chars().enumerate() {
        if i >= char_idx {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn byte_to_char_index(text: &str, byte: usize) -> usize {
    text[..byte.min(text.len())].chars().count()
}

/// 字符偏移 -> 字节偏移
pub fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(text.len())
}

/// 判断一次选区适不适合当作一个「词」来全文高亮。
///
/// 返回 `(词, 是否整词匹配)`：选区两端都贴着单词字符说明只圈到了半截词
/// （比如从 `foo_bar` 里选了 `foo`），这时退回子串匹配更符合直觉。
/// 跨行、纯空白、过长的选区返回 None——那些通常是整段代码，标不出来。
fn selection_term(text: &str, a: usize, b: usize) -> Option<(String, bool)> {
    if a >= b || b > text.len() {
        return None;
    }
    let raw = &text[a..b];
    if raw.contains('\n') {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_TERM_CHARS {
        return None;
    }
    // trim 掉的前导空白会让左端点右移，边界判断要用 trim 后的位置
    let ta = a + (raw.len() - raw.trim_start().len());
    let tb = ta + trimmed.len();
    let glued = text[..ta]
        .chars()
        .next_back()
        .is_some_and(crate::find::is_word_char)
        || text[tb..]
            .chars()
            .next()
            .is_some_and(crate::find::is_word_char);
    Some((trimmed.to_string(), !glued))
}

/// 用上一帧的选区刷新选词高亮。
///
/// 必须在排版之前读：`TextEdit` 这一帧才刚把鼠标选区写进 state，
/// 而 galley 已经排完了，放到后面就只能等下一帧。
fn sync_occurrences(ui: &Ui, file: &mut OpenFile, edit_id: egui::Id) {
    let plan = match TextEdit::load_state(ui.ctx(), edit_id) {
        Some(state) => state
            .cursor
            .char_range()
            .filter(|range| !range.is_empty())
            .map(|range| {
                let [min, max] = range.sorted_cursors();
                (min.index.0, max.index.0)
            })
            .and_then(|(a, b)| {
                selection_term(
                    &file.text,
                    char_to_byte(&file.text, a),
                    char_to_byte(&file.text, b),
                )
            }),
        None => None,
    };
    if plan == file.occurrence_term {
        return;
    }
    let list = match &plan {
        Some((term, whole)) => crate::find::find_occurrences(&file.text, term, *whole),
        None => Vec::new(),
    };
    file.occurrence_term = plan;
    file.occurrences = Arc::new(list);
    // 高亮变了要保证再画一帧，否则鼠标停下后的最后一次选区可能永远不生效
    ui.ctx().request_repaint();
}

/// 把查找匹配和选词出现合并成一份按起点升序的着色区间，交给排版器一次扫完。
///
/// 两者重叠时保留查找的底色：`append_with_matches` 先到先得，
/// 所以查找段要排在选词段前面，靠稳定排序保持这个次序。
fn merge_overlay(
    matches: &[(usize, usize)],
    current: Option<usize>,
    occurrences: &[(usize, usize)],
    match_bg: Color32,
    cur_match_bg: Color32,
    occ_bg: Color32,
) -> Vec<Seg> {
    let mut out = Vec::with_capacity(matches.len() + occurrences.len());
    for (i, (a, b)) in matches.iter().enumerate() {
        let bg = if Some(i) == current {
            cur_match_bg
        } else {
            match_bg
        };
        out.push((*a, *b, bg));
    }
    out.extend(occurrences.iter().map(|(a, b)| (*a, *b, occ_bg)));
    out.sort_by_key(|seg| seg.0);
    out
}

/// 画一个编辑面板。
///
/// `pane` 是这块面板的身份，用来给滚动位置和光标做持久化 id。
/// 同一个文件可能在两块面板里出现（对比 / 边看边写），
/// 少了这个参数两边就会共用一份 state，光标互相打架。
/// `wrap` 是自动换行开关：开着长行折进视口，关着长行横向滚出去。
pub fn show(
    ui: &mut Ui,
    file: &mut OpenFile,
    hl: &mut Highlighter,
    font_size: f32,
    dark: bool,
    pane: egui::Id,
    wrap: bool,
) -> EditorOutput {
    if file.large {
        return show_large(ui, file, font_size, dark, pane);
    }

    // 外部编辑（插入日志块 / 替换）先落地，再量行数。
    // 顺序反了的话，这一帧的行数还是旧文本的，而排版表已经按新文本排好了，
    // 两边对不上，跳转只能退回「行号 × 行高」的粗算——折行的文件里能差出上百行，
    // 插完日志块就被甩回文件上面去。
    if let Some(edit) = file.pending_edit.take() {
        file.apply_edit(edit);
    }

    let scroll_id = ui.make_persistent_id(("editor_scroll", pane, file.path.clone()));
    let edit_id = ui.make_persistent_id(("editor_text", pane, file.path.clone()));

    // 键盘上的跨行块编辑同样要在量行数之前落地，理由和上面的 pending_edit 一样。
    // 列块排在它前面：列块生效时连 Tab 都算「往每行插一个制表符」，
    // 晚一步就被 `block_keys` 拿去当成对焦点行缩进了。
    let column_edited = column_keys(ui, file, edit_id);
    let block_edited = block_keys(ui, file, edit_id);

    let line_count = file.line_count().max(1);
    let font_id = FontId::monospace(font_size);
    // 与 theme 保持一致的固定行高，避免中英文混排时行高抖动
    let row_height = theme::mono_row_height(font_size, ui.ctx().pixels_per_point());
    let char_width = ui.fonts_mut(|f| f.glyph_width(&font_id, '0')).max(1.0);

    let digits = line_count.to_string().len().max(2);
    let gutter_width = char_width * digits as f32 + 18.0;

    let num_color = if dark {
        Color32::from_rgb(108, 116, 128)
    } else {
        Color32::from_rgb(150, 156, 166)
    };
    let active_num_color = if dark {
        Color32::from_rgb(215, 220, 226)
    } else {
        Color32::from_rgb(38, 44, 52)
    };
    let current_line_bg = if dark {
        Color32::from_rgba_unmultiplied(255, 255, 255, 12)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 9)
    };
    let match_bg = if dark {
        Color32::from_rgb(90, 78, 20)
    } else {
        Color32::from_rgb(255, 226, 140)
    };
    let cur_match_bg = if dark {
        Color32::from_rgb(190, 140, 20)
    } else {
        Color32::from_rgb(255, 170, 40)
    };
    // 选词高亮要比查找淡一档，两种高亮同时在场时不能互相盖掉
    let occ_bg = if dark {
        Color32::from_rgb(45, 68, 88)
    } else {
        Color32::from_rgb(190, 215, 240)
    };
    // SQL 报错的语句：半透明红，笔画还得能看清，这条语句人是要照着改的
    let err_bg = if dark {
        Color32::from_rgba_unmultiplied(196, 60, 52, 96)
    } else {
        Color32::from_rgba_unmultiplied(224, 82, 72, 78)
    };
    // 列块敲过一下之后矩形收成一条竖线，没有区间可涂：用更淡的一档把每行的
    // 插入点标出来，不然屏幕上只剩一根会闪的竖线，看不见别的行也在那里
    let caret_col = if dark {
        Color32::from_white_alpha(30)
    } else {
        Color32::from_black_alpha(24)
    };

    // 列块的底色区间在这里算完带走：排版器只拿得到文本，问不到行列坐标。
    // 文本在这一帧里不会再变（列块生效时输入全被摘走），按 `file.text` 算的
    // 字节偏移和它排版的那份是同一份。
    let column_segs: Vec<Seg> = file
        .column
        .map(|block| {
            let bg = if block.cells.0 == block.cells.1 {
                caret_col
            } else {
                ui.visuals().selection.bg_fill
            };
            block
                .paint_spans(&file.text, &file.line_offsets)
                .into_iter()
                .map(|(a, b)| (a, b, bg))
                .collect()
        })
        .unwrap_or_default();

    // 外部跳转：设置光标位置并滚动到对应行。
    // 注意首帧 TextEdit 还没有 state，此时不能把 pending_jump 丢掉，
    // 否则「查找跳到首个匹配」这类刚打开就发起的跳转会静默失效。
    let mut jump_line: Option<usize> = None;
    // 焦点要等 TextEdit 自己 interact 完再要：见下面 `want_focus` 的注释。
    let mut want_focus = false;
    if let Some(byte) = file.pending_jump {
        let byte = byte.min(file.text.len());
        let char_idx = byte_to_char_index(&file.text, byte);
        if let Some(mut state) = TextEdit::load_state(ui.ctx(), edit_id) {
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(
                    egui::text::CCursor::new(char_idx),
                )));
            state.store(ui.ctx(), edit_id);
            file.pending_jump = None;
            file.caret_byte = byte;
            jump_line = Some(file.line_of_byte(byte));
            // 查找时不能抢焦点，否则用户打第二个字符就被弹回编辑器
            want_focus = !std::mem::take(&mut file.jump_without_focus);
        }
    }

    // 外部发起的选区（脚本、以后可能的「跳到定义并选中」）：
    // 和鼠标拖选一样写进 state，所以选词高亮会照常触发。
    // state 还没建好的首帧要留着，下一帧再试。
    // request_focus 不能省：TextEdit 在没有焦点的那一帧会把选区压回单光标。
    if let Some((a, b)) = file.pending_select {
        let range = (a.min(file.text.len()), b.min(file.text.len()));
        if let Some(mut state) = TextEdit::load_state(ui.ctx(), edit_id) {
            let ca = byte_to_char_index(&file.text, range.0);
            let cb = byte_to_char_index(&file.text, range.1);
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(cb),
                    egui::text::CCursor::new(ca),
                )));
            state.store(ui.ctx(), edit_id);
            want_focus = true;
            file.pending_select = None;
        }
    }

    // 选中一个词就把全文的相同词一起标出来，方便肉眼定位
    sync_occurrences(ui, file, edit_id);

    // 折行之后一个逻辑行会占好几视觉行，行号和当前行底色都得按视觉行重新对齐。
    // 这张 (每行起始 y, 正文总高) 的表由排版器每帧从排好的 galley 里抽出来。
    let row_tops: RefCell<(Vec<f32>, f32)> = RefCell::new((Vec::new(), 0.0));

    // 不折行时长行会比面板还宽，这时候要能横向滚出去；行号栏在滚动区外面，
    // 滚多远都钉在左边不动。折行时正文铺满视口宽度就不会超出，横向条自己不会出现。
    let mut area = if wrap {
        ScrollArea::vertical()
    } else {
        ScrollArea::both()
    };
    area = area.id_salt(scroll_id).auto_shrink([false, false]);

    let mut changed = false;

    ui.spacing_mut().item_spacing.y = 0.0;
    ui.horizontal_top(|ui| {
        // 行号栏先占掉左边那一格，剩下的整块都给滚动区
        let (gutter_rect, _) = ui.allocate_exact_size(
            Vec2::new(gutter_width, ui.available_height()),
            Sense::hover(),
        );

        let out = area.show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;

            let fg = hl.fg;
            // SQL 模式让任意扩展名都按 SQL 上色：语法选取只看扩展名，
            // 换个名字拿去问比给高亮器一路加标志干净。只用于取语法，不碰磁盘。
            let path = if file.sql_mode {
                file.path.with_extension("sql")
            } else {
                file.path.clone()
            };
            // 高亮必须跟着 layouter 实际拿到的文本算：TextEdit 会先应用本帧的编辑
            // （外部插入日志块、键盘输入）再回调 layouter，提前算好的 spans
            // 一旦字节数对不上就会切坏 UTF-8 字符。
            let matches = file.matches.clone();
            let occurrences = file.occurrences.clone();
            let sql_errors = file.sql_errors.clone();
            let current_match = file.current_match;
            let mut layouter =
                |ui: &Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| -> Arc<Galley> {
                    let text = buf.as_str();
                    let spans = hl.highlight(Some(&path), text);
                    // 报错的语句排在最前：`paint_overlay` 先到先得，
                    // 红底不能被查找 / 选词高亮盖掉——那条语句才是这一帧要人看的地方。
                    // 列块排在最前：`paint_overlay` 先到先得，用户正在敲的那一片
                    // 底色不能被报错红条、查找或选词盖掉。
                    let mut overlay: Vec<Seg> = column_segs.clone();
                    overlay.extend(sql_errors.iter().map(|(a, b)| (*a, *b, err_bg)));
                    overlay.extend(merge_overlay(
                        &matches,
                        current_match,
                        &occurrences,
                        match_bg,
                        cur_match_bg,
                        occ_bg,
                    ));
                    // wrap_width 是 TextEdit 这一帧真正能给到文字的宽度：开了横向滚动它是
                    // 无穷大（不折行时本来就要保持原样），折行时正好就是视口宽度。
                    let galley = build_galley(
                        ui,
                        text,
                        &spans,
                        &overlay,
                        &font_id,
                        fg,
                        row_height,
                        if wrap { wrap_width } else { f32::INFINITY },
                    );
                    *row_tops.borrow_mut() = (line_row_tops(&galley), galley.rect.height());
                    galley
                };

            let editor = TextEdit::multiline(&mut file.text)
                .id(edit_id)
                .code_editor()
                // Tab 留在正文里用来缩进，不再被 egui 拿去切焦点。
                // 默认是 `false`：那时 Tab 连 TextEdit 都进不去，只会跳到下一个控件。
                .lock_focus(true)
                .font(font_id.clone())
                .desired_width(f32::INFINITY)
                .desired_rows(line_count)
                .frame(egui::Frame::NONE)
                .margin(egui::Margin::symmetric(6, 4))
                .layouter(&mut layouter);

            let response = ui.add(editor);

            // 点在最后一行下面的空白里：TextEdit 只占排版出来的那几行高，下面这一大片
            // 是 ScrollArea 的空地，这一下既不改光标也不抢焦点——光标留在原处，用户以为
            // 点到了最后一行，接着 Ctrl+Enter 跑的还是上一句。按编辑器惯例，落到文末。
            if blank_below_click(ui, &response, wrap).is_some() {
                let end = file.text.len();
                let chars = byte_to_char_index(&file.text, end);
                let (line, col) = char_index_to_pos(&file.text, chars);
                file.caret_byte = end;
                file.line = line;
                file.col = col;
                file.selection.clear();
                file.selection_range = None;
                if let Some(mut state) = TextEdit::load_state(ui.ctx(), edit_id) {
                    state
                        .cursor
                        .set_char_range(Some(egui::text::CCursorRange::one(CCursor::new(chars))));
                    state.store(ui.ctx(), edit_id);
                }
                // 同上面 want_focus 的道理：焦点只能在 TextEdit 自己 interact 完之后要，
                // 已经拿着焦点时也别再要，免得打断输入法组字
                if !ui.memory(|m| m.has_focus(edit_id)) {
                    ui.memory_mut(|m| m.request_focus(edit_id));
                }
                ui.ctx().request_repaint();
            }

            // 按住 Alt 拖选（Notepad++ 的习惯）：松手那一帧把这条线性选区折成矩形。
            // 拖的途中不折：egui 每帧都拿它的按下点重算选区，写回去的竖线撑不过下一帧。
            if response.drag_stopped() && ui.input(|i| i.modifiers.alt) {
                fold_column(ui, file, edit_id);
            }

            // 焦点只能在 TextEdit 自己 interact 之后再要。
            // 点顶栏「日志块」这类按钮时，这一帧既有鼠标点击、鼠标又不在正文上，
            // egui 的 interact 会对「点了别处」的那个已聚焦控件 surrender_focus；
            // 在 add 之前要来的焦点会被它当场抹掉，表现为插完块光标不见了、字也打不了。
            // 已经有焦点就不要再要：`request_focus` 顺带打断输入法组字。
            if want_focus && !ui.memory(|m| m.has_focus(edit_id)) {
                ui.memory_mut(|m| m.request_focus(edit_id));
            }

            // 按住左拖到视口左右边缘时把内容横向推过去，不然选区永远圈不出屏幕。
            if !wrap {
                auto_scroll_x(ui, &response);
            }

            // TextEdit 的 response.rect 已经是去掉 margin 的文字区，
            // 不能再加 4.0，否则行号/当前行底色会比文字低 4pt。
            let text_top = response.rect.top();
            let (tops, text_height) = &*row_tops.borrow();

            // 当前行底色画在滚动区里面，这样它才跟着正文一起滚、被视口裁掉。
            // 折行时这一行可能占了三四视觉行，底色要一起盖住。
            if file.line >= 1 && file.line <= line_count {
                let i = file.line - 1;
                let y = line_top(tops, i, line_count, row_height);
                let h = line_bottom(tops, i, line_count, row_height, *text_height) - y;
                let rect = Rect::from_min_size(
                    egui::pos2(response.rect.left(), text_top + y),
                    Vec2::new(response.rect.width(), h),
                );
                ui.painter().rect_filled(rect, 0.0, current_line_bg);
            }

            // 外部跳转：滚到目标行。折行后行与行的间距不一样，只能查刚排好的表。
            // 横向范围直接给当前视口，等于不动，免得跳一次行把水平位置也甩掉。
            if let Some(line) = jump_line {
                let y = text_top + line_top(tops, line, line_count, row_height);
                ui.scroll_to_rect(
                    Rect::from_x_y_ranges(ui.clip_rect().x_range(), y..=y + row_height),
                    Some(egui::Align::Center),
                );
            }

            // 块编辑 / 列块改完正文后，把光标所在行滚进视口。
            //
            // 这几条路是在 `ui.add(TextEdit)` 之前直接改的 `file.text`，TextEdit 自己
            // 没改过文本，`response.changed()` 是 false，它那套「跟着光标自动滚」不会
            // 触发。不补这一下的话，在最后一行回车后新行就停在视口下面，滚动条不动。
            // align 给 None：只在看不见时才滚，并且只滚到刚好露出来（末行即贴底）。
            if std::mem::take(&mut file.scroll_to_cursor) {
                let i = file.line.saturating_sub(1).min(line_count.saturating_sub(1));
                let y = text_top + line_top(tops, i, line_count, row_height);
                let mut bottom =
                    text_top + line_bottom(tops, i, line_count, row_height, *text_height);
                if i + 1 >= line_count {
                    // 末行：把内容底边（含 TextEdit 的上下边距）一起算进去，
                    // 滚动条才会真正滑到最底，而不是停在差几个像素的位置。
                    bottom = bottom.max(ui.min_rect().bottom());
                }
                ui.scroll_to_rect(
                    Rect::from_x_y_ranges(ui.clip_rect().x_range(), y..=bottom.max(y + row_height)),
                    None,
                );
            }

            // 同步光标行列到状态栏
            if let Some(state) = TextEdit::load_state(ui.ctx(), edit_id) {
                if let Some(range) = state.cursor.char_range() {
                    let byte = char_to_byte(&file.text, range.primary.index.0);
                    file.caret_byte = byte;
                    let (l, c) = char_index_to_pos(&file.text, range.primary.index.0);
                    file.line = l;
                    file.col = c;

                    // 选区文本：Ctrl+F 时可以直接拿去搜。
                    // 只在真的有选区时才分配字符串。
                    if range.is_empty() {
                        file.selection.clear();
                        file.selection_range = None;
                    } else {
                        let [min, max] = range.sorted_cursors();
                        let (a, b) = (
                            char_to_byte(&file.text, min.index.0),
                            char_to_byte(&file.text, max.index.0),
                        );
                        if a < b && b <= file.text.len() {
                            file.selection.clear();
                            file.selection.push_str(&file.text[a..b]);
                            file.selection_range = Some((a, b));
                        } else {
                            file.selection_range = None;
                        }
                    }
                }
            }

            (response.changed(), text_top)
        });
        changed = out.inner.0 || block_edited || column_edited;

        // 行号画在滚动区外面，可见范围得自己按视口算；clip 也收到视口那一格，
        // 不然最下面半行数字会印到横向滚动条上去。
        let (tops, _) = std::mem::take(&mut *row_tops.borrow_mut());
        let view = Rect::from_x_y_ranges(gutter_rect.x_range(), out.inner_rect.y_range());
        let painter = ui.painter_at(view);
        // 正文顶边是带滚动偏移的绝对 y，从滚动区里面带出来，行号照它对齐
        let text_top = out.inner.1;
        let (first, last) = visible_lines(&tops, line_count, text_top, view, row_height);

        for i in first..last {
            let y = text_top + line_top(&tops, i, line_count, row_height);
            let is_current = i + 1 == file.line;
            painter.text(
                egui::pos2(gutter_rect.right() - 8.0, y + row_height * 0.5),
                egui::Align2::RIGHT_CENTER,
                (i + 1).to_string(),
                FontId::monospace(font_size * 0.88),
                if is_current {
                    active_num_color
                } else {
                    num_color
                },
            );
        }
    });

    if changed {
        file.refresh_dirty();
        file.reindex();
        file.matches = Arc::new(Vec::new());
        file.current_match = None;
        // SQL 报错的区间是按提交那一刻的文本算的，改过就不作数了
        file.sql_errors = Arc::new(Vec::new());
    }

    EditorOutput { changed }
}

/// 从排好的 galley 里抽出每个逻辑行的起始 y（相对正文顶边）。
///
/// `ends_with_newline` 正好标在段落（也就是逻辑行）的最后一视觉行上，
/// 顺着它切段就能把「第 i 行折成了哪几视觉行」还原出来。
fn line_row_tops(galley: &Galley) -> Vec<f32> {
    let mut tops = Vec::new();
    let mut starts_line = true;
    for row in &galley.rows {
        if starts_line {
            tops.push(row.pos.y);
            starts_line = false;
        }
        if row.ends_with_newline {
            starts_line = true;
        }
    }
    tops
}

/// 逻辑行 `i` 的起始 y。表和行数对不上（刚改完文本、还没重排）就退回一行一视觉行。
fn line_top(tops: &[f32], i: usize, line_count: usize, row_height: f32) -> f32 {
    if tops.len() != line_count {
        return i as f32 * row_height;
    }
    tops[i.min(line_count - 1)]
}

/// 逻辑行 `i` 的下边界：下一行的起点，最后一行接到正文底部。
fn line_bottom(
    tops: &[f32],
    i: usize,
    line_count: usize,
    row_height: f32,
    text_height: f32,
) -> f32 {
    if tops.len() != line_count {
        return line_top(tops, i, line_count, row_height) + row_height;
    }
    if i + 1 < line_count {
        tops[i + 1]
    } else {
        text_height.max(tops[i] + row_height)
    }
}

/// 视口里能看到哪些逻辑行 `[first, last)`。
///
/// 折行后行距不一样，不能再拿「偏移 ÷ 行高」当行号，得在表上找；
/// 表对不上时才退回等距算法。
fn visible_lines(
    tops: &[f32],
    line_count: usize,
    text_top: f32,
    view: Rect,
    row_height: f32,
) -> (usize, usize) {
    if tops.len() != line_count {
        let first = ((view.top() - text_top) / row_height).floor().max(0.0) as usize;
        let last = (((view.bottom() - text_top) / row_height).ceil()).max(0.0) as usize;
        return (first.min(line_count), last.min(line_count));
    }
    let top = (view.top() - text_top).max(0.0);
    let bottom = view.bottom() - text_top;
    let first = tops.partition_point(|t| *t <= top).saturating_sub(1);
    let last = tops.partition_point(|t| *t < bottom).min(line_count);
    (first, last.max(first))
}

/// 大文件：只读虚拟渲染，只画可见行，内存和耗时都与文件大小无关。
fn show_large(
    ui: &mut Ui,
    file: &mut OpenFile,
    font_size: f32,
    dark: bool,
    pane: egui::Id,
) -> EditorOutput {
    let font_id = FontId::monospace(font_size);
    let row_height = theme::mono_row_height(font_size, ui.ctx().pixels_per_point());
    let char_width = ui.fonts_mut(|f| f.glyph_width(&font_id, '0')).max(1.0);
    let line_count = file.line_count();
    let digits = line_count.to_string().len().max(2);
    let gutter_width = char_width * digits as f32 + 18.0;

    let fg = if dark {
        Color32::from_rgb(212, 217, 224)
    } else {
        Color32::from_rgb(40, 44, 52)
    };
    let num_color = if dark {
        Color32::from_rgb(100, 108, 120)
    } else {
        Color32::from_rgb(150, 156, 166)
    };

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!(
                "大文件只读预览 · {} 行 · {} · 仅渲染可见行",
                line_count,
                human_size(file.bytes_len)
            ))
            .size(crate::theme::sm(ui))
            .weak(),
        );
    });

    let mut jump = file.pending_jump.take();
    let mut area = ScrollArea::vertical()
        .id_salt(ui.make_persistent_id(("large_scroll", pane, file.path.clone())))
        .auto_shrink([false, false]);
    if let Some(byte) = jump.take() {
        let line = file.line_of_byte(byte.min(file.text.len()));
        area = area.vertical_scroll_offset((line as f32 * row_height - 80.0).max(0.0));
    }

    area.show_rows(ui, row_height, line_count, |ui, range| {
        for i in range {
            let text = file.line_text(i);
            let y = ui.cursor().top();
            let (rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), row_height), Sense::hover());
            let painter = ui.painter_at(rect);
            painter.text(
                egui::pos2(rect.left() + gutter_width - 8.0, y + row_height * 0.5),
                egui::Align2::RIGHT_CENTER,
                (i + 1).to_string(),
                FontId::monospace(font_size * 0.88),
                num_color,
            );
            if !text.is_empty() {
                painter.text(
                    egui::pos2(rect.left() + gutter_width + 6.0, y + row_height * 0.5),
                    egui::Align2::LEFT_CENTER,
                    text,
                    font_id.clone(),
                    fg,
                );
            }
        }
    });

    EditorOutput { changed: false }
}

pub fn human_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 这一帧是不是按在了正文最后一行下面的空白里（滚动条那一条不算）。
///
/// TextEdit 的矩形只到排出来的最后一行，下面那一大片是 ScrollArea 的空地，
/// 点它既不改光标也不要焦点。给出来的是按下的位置，调用方拿它把光标落到文末。
fn blank_below_click(ui: &Ui, response: &egui::Response, wrap: bool) -> Option<egui::Pos2> {
    let pos = ui.input(|i| {
        i.pointer
            .primary_pressed()
            .then(|| i.pointer.interact_pos())
            .flatten()
    })?;
    let view = ui.clip_rect();
    let scroll = &ui.spacing().scroll;
    // 滚动条贴着视口右边；不折行时底下还多一条横向的
    let bar = scroll.bar_width + scroll.bar_outer_margin + 1.0;
    let bottom = if wrap { view.max.y } else { view.max.y - bar };
    let live = egui::Rect::from_min_max(view.min, egui::pos2(view.max.x - bar, bottom));
    (live.contains(pos) && pos.y > response.rect.bottom()).then_some(pos)
}

/// 拖选靠近视口左右边缘时自动横向滚动。
///
/// egui 的选区只跟着指针走，而指针出不了视口，所以长行一超出屏幕就没法继续往外面圈。
/// 这里在按住不放且指针贴边时逐帧推一格，并且主动要下一帧——指针停在边上是不发事件的。
fn auto_scroll_x(ui: &Ui, response: &egui::Response) {
    /// 离边缘多近开始滚（pt）
    const EDGE: f32 = 28.0;
    /// 每帧滚多少（pt）
    const STEP: f32 = 14.0;

    if !response.is_pointer_button_down_on() {
        return;
    }
    let Some(pos) = ui.input(|i| i.pointer.interact_pos()) else {
        return;
    };
    let clip = ui.clip_rect();
    // 已经滚到头就别再刷帧了：正文右缘抵着视口右缘时，没有东西可以再滚出来
    let dx = if pos.x >= clip.right() - EDGE && response.rect.right() > clip.right() + STEP {
        -STEP
    } else if pos.x <= clip.left() + EDGE && response.rect.left() < clip.left() - STEP {
        STEP
    } else {
        return;
    };
    // scroll_with_delta 给的是「内容往哪儿挪」，符号和偏移量是反的
    ui.scroll_with_delta_animation(Vec2::new(dx, 0.0), egui::style::ScrollAnimation::none());
    ui.ctx().request_repaint();
}

fn build_galley(
    ui: &Ui,
    text: &str,
    spans: &[LineSpans],
    overlay: &[Seg],
    font_id: &FontId,
    fallback: Color32,
    line_height: f32,
    max_width: f32,
) -> Arc<Galley> {
    let mut job = LayoutJob::default();
    // 横向滚动的代价是不折行：这里给无穷大，一行就排一个视觉行；
    // 折行时给的是 TextEdit 实际可用的视口宽度。
    job.wrap.max_width = max_width;

    let base = TextFormat {
        font_id: font_id.clone(),
        color: fallback,
        // 固定行高：中英文混排时行高不抖动，基线由字体的 y_offset_factor 校正
        line_height: Some(line_height),
        valign: egui::Align::BOTTOM,
        ..Default::default()
    };

    let total_lines = text.split('\n').count();
    let mut line_start = 0usize;

    // 等宽字体里 ASCII 一格约 0.55em，而 CJK 字形按 1em 排，中文只占 1.82 格，
    // 后面的英文列就会整体前移。给每个双宽字符补一点前导空白，让它正好占两格；
    // leading_space 不占字符，光标和选区的下标不受影响。
    let (cell_width, wide_advance) =
        ui.fonts_mut(|f| (f.glyph_width(font_id, '0'), f.glyph_width(font_id, '中')));
    let wide_pad = (2.0 * cell_width - wide_advance).max(0.0);

    for (i, line) in text.split('\n').enumerate() {
        let line_end = line_start + line.len();

        match spans.get(i) {
            Some(parts) if !parts.is_empty() => {
                let mut offset = line_start;
                for (color, piece) in parts {
                    append_piece(&mut job, piece, &colored(&base, *color), wide_pad);
                    offset += piece.len();
                }
                // 高亮结果可能丢掉了行尾空白，补齐保证行宽正确
                if offset < line_end {
                    append_piece(
                        &mut job,
                        &text[offset..line_end],
                        &colored(&base, fallback),
                        wide_pad,
                    );
                }
            }
            _ => {
                if !line.is_empty() {
                    append_piece(&mut job, line, &colored(&base, fallback), wide_pad);
                }
            }
        }

        if i + 1 < total_lines {
            job.append("\n", 0.0, base.clone());
        }
        line_start = line_end + 1;
    }

    let mut galley = ui.fonts_mut(|f| f.layout_job(job));
    paint_overlay(&mut galley, text, overlay);
    galley
}

fn colored(base: &TextFormat, color: Color32) -> TextFormat {
    let mut f = base.clone();
    f.color = color;
    f
}

/// 把命中底色画进每一行的字形网格里。
///
/// 不用 `TextFormat::background`：egui 那个矩形是「基线减主字体 ascent」往下数一个
/// 行高，而我们的行高是硬指定的，主字体（Consolas）又比中文矮一截。实测 14 号字，
/// 英文行底色比正文低 0.9pt，中文行直接低 4.9pt——高亮整条压在下一行头上。
/// 自己按视觉行画就没有这个问题，次序上也和 egui 的选区一样排在字形之前，不会盖字。
fn paint_overlay(galley: &mut Arc<Galley>, text: &str, overlay: &[Seg]) {
    let ranges = char_ranges(text, overlay);
    if ranges.is_empty() {
        return;
    }
    let galley = Arc::make_mut(galley);
    for (from, to, color) in ranges {
        let min = galley.layout_from_cursor(CCursor::new(from));
        let max = galley.layout_from_cursor(CCursor::new(to));
        for ri in min.row..=max.row {
            let placed = &mut galley.rows[ri];
            let row = Arc::make_mut(&mut placed.row);
            // 中间几行是被折出来的，整行都要上色
            let left = if ri == min.row {
                row.x_offset(min.column)
            } else {
                0.0
            };
            let right = if ri == max.row {
                row.x_offset(max.column)
            } else {
                row.size.x
            };
            let y = row.size.y;
            if right <= left || y <= 0.0 {
                continue;
            }
            insert_rect(
                row,
                Rect::from_min_max(pos2(left, 0.0), pos2(right, y)),
                color,
            );
        }
    }
}

/// 往一行的网格里插一个底色矩形，插在最靠前的字形三角形之前，这样它压在文字底下。
fn insert_rect(row: &mut Row, rect: Rect, color: Color32) {
    let mesh = &mut row.visuals.mesh;
    let start = row.visuals.glyph_index_start;
    let before = mesh.indices.len();
    mesh.add_colored_rect(rect, color);
    if mesh.indices.len() != before + 6 {
        // 不是「一个矩形 6 个索引」的网格（换了 epaint 版本才会这样），放弃这块底色
        return;
    }
    let tri: Vec<u32> = mesh.indices[before..before + 6].to_vec();

    for i in (start..before).rev() {
        mesh.indices.swap(i, i + 6);
    }
    mesh.indices[start..start + 6].clone_from_slice(&tri);
    row.visuals.mesh_bounds = mesh.calc_bounds();
}

/// 字节区间 -> 字符区间：epaint 的游标数的是字符，不是字节。
///
/// 端点先夹回字符边界（区间来自上一帧，文本可能已经变了），再一遍扫描全文换算，
/// 避免每个命中都从头数一遍字符。
fn char_ranges(text: &str, overlay: &[Seg]) -> Vec<(usize, usize, Color32)> {
    let mut clipped: Vec<(usize, usize, Color32)> = Vec::with_capacity(overlay.len());
    let mut marks: Vec<usize> = Vec::with_capacity(overlay.len() * 2);
    for &(a, b, color) in overlay {
        let (a, b) = (snap_up(text, a), snap_down(text, b));
        if a >= b {
            continue;
        }
        clipped.push((a, b, color));
        marks.push(a);
        marks.push(b);
    }
    if clipped.is_empty() {
        return Vec::new();
    }
    marks.sort_unstable();
    marks.dedup();
    let offsets = char_offsets(text, &marks);
    let at = |byte: usize| -> usize {
        marks
            .binary_search(&byte)
            .map(|k| offsets[k])
            .unwrap_or_default()
    };
    clipped
        .into_iter()
        .map(|(a, b, color)| (at(a), at(b), color))
        .collect()
}

/// `marks` 里每个字节位置对应的字符下标（调用方保证都已落在字符边界上）。
fn char_offsets(text: &str, marks: &[usize]) -> Vec<usize> {
    let mut out = vec![0usize; marks.len()];
    let mut k = 0usize;
    let mut chars = 0usize;
    for (byte, _) in text.char_indices() {
        while k < marks.len() && marks[k] <= byte {
            out[k] = chars;
            k += 1;
        }
        chars += 1;
    }
    // 剩下的都是 text.len() 这类「文末」位置
    for slot in out.iter_mut().skip(k) {
        *slot = chars;
    }
    out
}

/// 写入一段文本。含双宽字符时把它们各自切成一段并补前导空白，
/// 使中文、全角标点都正好占两个等宽格。
fn append_piece(job: &mut LayoutJob, text: &str, format: &TextFormat, wide_pad: f32) {
    if wide_pad <= 0.0 || !text.chars().any(is_wide) {
        job.append(text, 0.0, format.clone());
        return;
    }

    let mut run_start = 0usize;
    for (i, ch) in text.char_indices() {
        if !is_wide(ch) {
            continue;
        }
        if run_start < i {
            job.append(&text[run_start..i], 0.0, format.clone());
        }
        let end = i + ch.len_utf8();
        job.append(&text[i..end], wide_pad, format.clone());
        run_start = end;
    }
    if run_start < text.len() {
        job.append(&text[run_start..], 0.0, format.clone());
    }
}

/// East Asian Wide / Fullwidth 字符（中文、全角标点、日韩文等）。
fn is_wide(ch: char) -> bool {
    ch.width() == Some(2)
}

/// 向后落到最近的字符边界（越界则停在末尾）。
fn snap_up(piece: &str, at: usize) -> usize {
    let mut at = at.min(piece.len());
    while at < piece.len() && !piece.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// 向前落到最近的字符边界。
fn snap_down(piece: &str, at: usize) -> usize {
    let mut at = at.min(piece.len());
    while at > 0 && !piece.is_char_boundary(at) {
        at -= 1;
    }
    at
}

pub fn cursor_text(file: &OpenFile) -> String {
    format!("行 {}, 列 {}", file.line, file.col)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 断言一次跨行块操作：改完的文本，加上选区两端各自落在哪儿。
    /// 端点写成「它前面的那段文本」，比一串字节数好核对。
    fn check_block(
        op: impl Fn(&str, usize, usize) -> Option<(String, usize, usize)>,
        text: &str,
        a: usize,
        b: usize,
        want_text: &str,
        want_a: &str,
        want_b: &str,
    ) {
        let (out, na, nb) = op(text, a, b).expect("这一次操作该有改动");
        assert_eq!(out, want_text, "正文");
        assert_eq!(&out[..na], want_a, "选区起点");
        assert_eq!(&out[..nb], want_b, "选区终点");
    }

    #[test]
    fn tab_indents_every_line_the_selection_touches() {
        check_block(
            indent_block,
            "aaa\nbbb\nccc\n",
            0,
            "aaa\nbbb".len(),
            "    aaa\n    bbb\nccc\n",
            // 起点跟着缩进一起往后挪，圈住的还是原来那两行
            "    ",
            "    aaa\n    bbb",
        );
        // 空选区：缩进落在光标处，不动行首
        check_block(
            indent_block,
            "aaa\nbbb\n",
            5,
            5,
            "aaa\nb    bb\n",
            "aaa\nb    ",
            "aaa\nb    ",
        );
        // 光标在行中间时插在光标处，行首不能凭空多出四个空格
        check_block(
            indent_block,
            "let x = 1;\n",
            8,
            8,
            "let x =     1;\n",
            "let x =     ",
            "let x =     ",
        );
    }

    /// 选到「aaa\\n」是连换行一起圈的，下一行没被碰到，不该跟着缩。
    #[test]
    fn a_selection_that_ends_on_a_new_line_leaves_that_line_out() {
        check_block(
            indent_block,
            "aaa\nbbb\n",
            0,
            4,
            "    aaa\nbbb\n",
            "    ",
            "    aaa\n",
        );
    }

    #[test]
    fn shift_tab_retreats_one_indent_unit_per_line() {
        check_block(
            outdent_block,
            "      aaa\n   bbb\n",
            0,
            16,
            "  aaa\nbbb\n",
            "",
            "  aaa\nbbb",
        );
        check_block(
            outdent_block,
            "\t\taaa\n",
            0,
            0,
            "\taaa\n",
            "",
            "",
        );
        // 光标本来陷在空格堆里：退一格后贴到缩进尾部，不会留在正文中间
        check_block(
            outdent_block,
            "    aaa\n",
            2,
            2,
            "aaa\n",
            "",
            "",
        );
        assert_eq!(
            outdent_block("aaa\nbbb\n", 0, 8),
            None,
            "没缩进可退就别动文本，更别把干净文件标成已修改"
        );
    }

    #[test]
    fn enter_repeats_the_indent_of_the_line_it_leaves() {
        check_block(
            newline_keep_indent,
            "    aaa\n",
            7,
            7,
            "    aaa\n    \n",
            "    aaa\n    ",
            "    aaa\n    ",
        );
        // CRLF 的文件续上 CRLF，别在同一个文件里混出两种行尾
        check_block(
            newline_keep_indent,
            "aaa\r\n",
            3,
            3,
            "aaa\r\n\r\n",
            "aaa\r\n",
            "aaa\r\n",
        );
        // 有选区时和普通回车一致：先删掉再换行
        check_block(
            newline_keep_indent,
            "  abc\n",
            2,
            5,
            "  \n  \n",
            "  \n  ",
            "  \n  ",
        );
    }

    #[test]
    fn ctrl_d_copies_the_lines_and_selects_the_copy() {
        check_block(
            duplicate_lines,
            "aaa\nbbb\n",
            5,
            5,
            "aaa\nbbb\nbbb\n",
            "aaa\nbbb\nb",
            "aaa\nbbb\nb",
        );
        check_block(
            duplicate_lines,
            "aaa\nbbb\n",
            0,
            4,
            "aaa\naaa\nbbb\n",
            "aaa\n",
            "aaa\naaa\n",
        );
        // 末行没有换行结尾时，先给上面那条补一个，别让两行粘成一行
        check_block(
            duplicate_lines,
            "aaa",
            0,
            0,
            "aaa\naaa",
            "aaa\n",
            "aaa\n",
        );
    }

    #[test]
    fn shift_alt_arrows_swap_the_block_with_the_neighbouring_line() {
        let down = |t: &str, a: usize, b: usize| move_lines(t, a, b, true);
        let up = |t: &str, a: usize, b: usize| move_lines(t, a, b, false);
        check_block(
            down,
            "aaa\nbbb\nccc\n",
            5,
            5,
            "aaa\nccc\nbbb\n",
            "aaa\nccc\nb",
            "aaa\nccc\nb",
        );
        check_block(
            up,
            "aaa\nbbb\nccc\n",
            5,
            5,
            "bbb\naaa\nccc\n",
            "b",
            "b",
        );
        // 整段一起走，选区还留在这段上
        check_block(
            down,
            "aaa\nbbb\nccc\n",
            0,
            "aaa\nbbb\n".len(),
            "ccc\naaa\nbbb\n",
            "ccc\n",
            "ccc\naaa\nbbb\n",
        );
        assert_eq!(move_lines("aaa\n", 0, 0, false), None, "第一行没法再往上");
        assert_eq!(
            move_lines("aaa\nbbb\n", 5, 5, true),
            None,
            "最后一行没法再往下"
        );
    }

    /// 换行符不统一的一段整体下移，事后每行还得是各自一行。
    #[test]
    fn a_block_move_falls_back_to_the_file_newline() {
        check_block(
            |t, a, b| move_lines(t, a, b, true),
            "aaa\r\nbbb",
            0,
            0,
            "bbb\r\naaa",
            "bbb\r\n",
            "bbb\r\n",
        );
    }

    /// 块头从 `[待执行]` 回写成 `[失败]` 会让正文整体前移几个字节，
    /// 红底要跟着挪；盖在改动里的那条说的是老句子，留着只会指错地方。
    #[test]
    fn an_edit_shifts_the_error_marks() {
        let marks = [(0, 2), (10, 12), (20, 35)];
        assert_eq!(
            shift_marks(&marks, 2, 14, 11),
            vec![(0, 2), (19, 34)],
            "改动之前的原样留下，之后的按增量平移，穿过去的丢掉"
        );
        assert_eq!(
            shift_marks(&marks, 0, 0, 6),
            vec![(6, 8), (16, 18), (26, 41)],
            "块头前面插一行，红底整体后移"
        );
    }

    /// 查找/选词高亮的底色必须严丝合缝盖住自己那一视觉行。
    ///
    /// 以前用 `TextFormat::background`，egui 那个矩形是从「基线减去主字体 ascent」
    /// 往下数一个行高，行高又是我们硬指定的：实测 14 号字英文行低 0.9pt，中文行低
    /// 4.9pt，整条底色压在下一行头上。改成自己往行网格里插矩形之后，矩形就该正好是
    /// `[0, 行高]`——旧实现里根本不会在网格里出现这块颜色，所以断言能挡住回归。
    #[test]
    fn overlay_highlight_covers_exactly_its_visual_row() {
        let ctx = egui::Context::default();
        let bg = Color32::from_rgb(9, 8, 7);
        let text = "aaa find aaa\n中文 查找 命中\n";
        let overlay = vec![
            (4usize, 8usize, bg),
            (
                text.find("查找").unwrap(),
                text.find("查找").unwrap() + "查找".len(),
                bg,
            ),
        ];
        let font_id = FontId::monospace(14.0);
        let line_height = theme::mono_row_height(14.0, 1.0);

        let mut captured: Option<Arc<Galley>> = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_pass(raw, |ctx| {
            ctx.root_ui(|ui| {
                captured = Some(build_galley(
                    ui,
                    text,
                    &[],
                    &overlay,
                    &font_id,
                    Color32::LIGHT_GRAY,
                    line_height,
                    f32::INFINITY,
                ));
            });
        });
        // 没有真的渲染器消费字体图集的增量，epaint 会在 drop 时断言
        out.textures_delta.clear();
        let galley = captured.expect("跑了一帧就有 galley");

        for (from, to, _) in &overlay {
            let min = galley.layout_from_cursor(CCursor::new(text[..*from].chars().count()));
            let max = galley.layout_from_cursor(CCursor::new(text[..*to].chars().count()));
            assert_eq!(min.row, max.row, "命中不该跨行");
            let placed = &galley.rows[min.row];
            let row = &placed.row;

            let hit: Vec<egui::Pos2> = row
                .visuals
                .mesh
                .vertices
                .iter()
                .filter(|v| v.color == bg)
                .map(|v| v.pos)
                .collect();
            assert_eq!(hit.len(), 4, "底色矩形的四个角");
            let left = hit.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
            let right = hit.iter().map(|p| p.x).fold(f32::MIN, f32::max);
            let top = hit.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
            let bottom = hit.iter().map(|p| p.y).fold(f32::MIN, f32::max);

            // 行内坐标：上沿贴着行顶，下沿正好一个行高
            assert!(top.abs() < 0.01, "底色顶边偏了 {top}");
            assert!((bottom - row.size.y).abs() < 0.01, "底色底边偏了");
            assert!(
                (left - row.x_offset(min.column)).abs() < 0.01,
                "底色左边偏了 {left}"
            );
            assert!(
                (right - row.x_offset(max.column)).abs() < 0.01,
                "底色右边偏了 {right}"
            );

            // 排在字形三角形之前，才不会盖住文字
            let idx = &row.visuals.mesh.indices;
            let start = row.visuals.glyph_index_start;
            let corners = row.visuals.mesh.vertices.len() - 4;
            assert!(
                idx[start..start + 6].iter().all(|i| *i as usize >= corners),
                "底色没有画在字形底下"
            );
            assert!(
                row.visuals.mesh_bounds.top() <= 0.01,
                "mesh_bounds 把底色裁掉了"
            );
        }
    }

    #[test]
    fn whole_word_selection_matches_whole_words() {
        let text = "fn foo() { foo(); }";
        let (term, whole) = selection_term(text, 11, 14).unwrap();
        assert_eq!(term, "foo");
        assert!(whole);
    }

    #[test]
    fn half_word_selection_falls_back_to_substring() {
        // 从 foo_bar 里只圈走 foo，右边还粘着下划线
        let (term, whole) = selection_term("foo_bar", 0, 3).unwrap();
        assert_eq!(term, "foo");
        assert!(!whole);
    }

    #[test]
    fn ignored_selections_return_none() {
        assert!(selection_term("a\nb", 0, 3).is_none());
        assert!(selection_term("hello", 2, 2).is_none());
        assert!(selection_term("   ", 0, 3).is_none());
        let long = "x".repeat(MAX_TERM_CHARS + 1);
        assert!(selection_term(&long, 0, long.len()).is_none());
    }

    #[test]
    fn padded_selection_uses_trimmed_bounds() {
        // 选区带了前后空格，整词判断要用 trim 之后的边界
        let text = "foo bar foo";
        let (term, whole) = selection_term(text, 3, 7).unwrap();
        assert_eq!(term, "bar");
        assert!(whole);
    }

    #[test]
    fn overlay_puts_find_before_occurrence() {
        let segs = merge_overlay(
            &[(4, 7)],
            Some(0),
            &[(0, 3), (4, 7)],
            Color32::RED,
            Color32::GREEN,
            Color32::BLUE,
        );
        assert_eq!(
            segs,
            vec![
                (0, 3, Color32::BLUE),
                (4, 7, Color32::GREEN),
                (4, 7, Color32::BLUE),
            ]
        );
    }

    /// 手工摆一个列块：`caret` 给字节位置，换算成 egui 那边数的字符下标。
    fn block_at(
        text: &str,
        lines: (usize, usize),
        cells: (usize, usize),
        focus: usize,
        caret: usize,
    ) -> ColumnBlock {
        ColumnBlock {
            lines,
            cells,
            focus_line: focus,
            caret_char: byte_to_char_index(text, caret),
        }
    }

    /// 断言一次列块编辑：改完的正文，加上收成的那条竖线停在第几列。
    fn check_column(
        text: &str,
        block: &ColumnBlock,
        op: ColumnOp<'_>,
        want: &str,
        want_cell: usize,
    ) {
        let (out, next) = column_edit(text, &compute_line_offsets(text), block, op)
            .expect("这一次该有改动");
        assert_eq!(out, want, "正文");
        assert_eq!(next.cells, (want_cell, want_cell), "改完收成一条竖线");
        assert_eq!(
            next.lines, block.lines,
            "列块覆盖的行数不该被一次插入改掉"
        );
    }

    #[test]
    fn column_cells_snap_to_whole_characters() {
        // 中文一个字两格：列落在字中间时整个字划到区间外，永远不会劈成两半
        let zh = "中文abc";
        assert_eq!(cells_of(zh), 7);
        assert_eq!(
            (byte_before_cell(zh, 1), byte_at_cell(zh, 1)),
            (0, 3),
            "第 1 列卡在「中」里面：左贴到字头、右贴到字尾"
        );
        assert_eq!(
            (byte_before_cell(zh, 3), byte_at_cell(zh, 3)),
            (3, 6),
            "第 3 列卡在「文」里面，一样整个字算它这边"
        );
        assert_eq!(byte_at_cell(zh, 99), zh.len(), "越界贴到行尾");
        assert_eq!(byte_before_cell(zh, 0), 0);
    }

    #[test]
    fn folding_needs_at_least_two_lines() {
        let text = "aaa\nbbb\n";
        let starts = compute_line_offsets(text);
        assert!(
            ColumnBlock::folded(text, &starts, 0, 2).is_none(),
            "同一行之内的矩形和普通选区没区别，不折"
        );
        assert!(ColumnBlock::folded(text, &starts, 3, 3).is_none(), "空选区不折");
        let block = ColumnBlock::folded(text, &starts, 0, 7).expect("跨两行就该折出来");
        assert_eq!(block.lines, (0, 1));
        assert_eq!(block.cells, (0, 3));
        assert_eq!(block.focus_line, 1, "焦点行跟着光标那一端");
        // 选到下一行的行首（8 正好是「ccc」开头）不算多圈一行，和缩进那条规矩一致
        let text = "aaa\nbbb\nccc\n";
        let edge = ColumnBlock::folded(text, &compute_line_offsets(text), 0, 8).expect("跨两行");
        assert_eq!(edge.lines, (0, 1), "第三行没被圈进来");
        assert_eq!(edge.cells, (0, 3));
    }

    #[test]
    fn column_insert_hits_every_line_it_covers() {
        let text = "aaa\nbbb\nccc\n";
        let block = block_at(text, (0, 1), (0, 3), 1, 7);
        check_column(text, &block, ColumnOp::Insert("X"), "X\nX\nccc\n", 1);
        // 竖线状态接着敲第二下：还是每行一个插入点，列号往后走一格
        let after = block_at("X\nX\nccc\n", (0, 1), (1, 1), 1, 3);
        check_column("X\nX\nccc\n", &after, ColumnOp::Insert("Y"), "XY\nXY\nccc\n", 2);
    }

    #[test]
    fn column_insert_pads_short_lines_to_the_same_column() {
        // 「b」那一行不够三格：先补两个空格顶上去，几行才对得齐
        let text = "aaa\nb\naaa\n";
        let block = block_at(text, (0, 2), (3, 3), 1, 5);
        let (out, next) = column_edit(
            text,
            &compute_line_offsets(text),
            &block,
            ColumnOp::Insert("X"),
        )
        .expect("该有改动");
        assert_eq!(out, "aaaX\nb  X\naaaX\n");
        assert_eq!(next.cells, (4, 4));
        assert_eq!(
            char_to_byte(&out, next.caret_char),
            "aaaX\nb  X".len(),
            "光标停在补完空格、插完字符的那一列"
        );
    }

    #[test]
    fn column_backspace_deletes_the_block_then_steps_left() {
        let text = "aaa\nbbb\n";
        let block = block_at(text, (0, 1), (0, 3), 1, 7);
        check_column(text, &block, ColumnOp::Backspace, "\n\n", 0);
        // 第 0 列没得再退：不动正文，键已经摘走了
        let at_zero = block_at("\n\n", (0, 1), (0, 0), 1, 1);
        assert!(
            column_edit("\n\n", &compute_line_offsets("\n\n"), &at_zero, ColumnOp::Backspace)
                .is_none(),
            "顶到行首就退不出去"
        );
        // 竖线状态退左边那一格，两行一起退
        let text = "aaa\nbbb\n";
        let line = block_at(text, (0, 1), (3, 3), 0, 3);
        check_column(text, &line, ColumnOp::Backspace, "aa\nbb\n", 2);
        // Delete 反过来吃右边那一格
        check_column(text, &block_at(text, (0, 1), (0, 0), 0, 0), ColumnOp::Delete, "aa\nbb\n", 0);
    }

    #[test]
    fn column_edit_keeps_chinese_whole() {
        // 中文一个字两格：圈住第 1~3 列正好盖住「中」「文」两个字，替换不能劈字
        let text = "中文一\n英文二\n";
        let block = block_at(text, (0, 1), (1, 3), 0, 3);
        let (out, next) = column_edit(
            text,
            &compute_line_offsets(text),
            &block,
            ColumnOp::Insert("X"),
        )
        .expect("该有改动");
        assert_eq!(out, "X一\nX二\n", "整字替换，不留半个汉字的乱码");
        assert_eq!(next.cells, (1, 1), "X 占一格");
    }

    #[test]
    fn column_copy_and_paint_spans_read_line_by_line() {
        let text = "aaa\nbb\ncccc\n";
        let block = block_at(text, (0, 2), (1, 3), 2, 12);
        // 每行截 [1,3) 那一截，第二行不够长就给它能给的
        assert_eq!(column_text(text, &compute_line_offsets(text), &block), "aa\nb\ncc");
        // 竖线状态没有区间，点亮右边那一格，不然画不出「每行都有插入点」
        let line = block_at(text, (0, 2), (1, 1), 2, 8);
        assert_eq!(
            line.paint_spans(text, &compute_line_offsets(text)),
            vec![(1, 2), (5, 6), (8, 9)]
        );
        // 顶到行尾就点亮左边那一格
        let tail = block_at("aa\nbb\n", (0, 1), (2, 2), 1, 5);
        assert_eq!(
            tail.paint_spans("aa\nbb\n", &compute_line_offsets("aa\nbb\n")),
            vec![(1, 2), (4, 5)]
        );
    }
}
