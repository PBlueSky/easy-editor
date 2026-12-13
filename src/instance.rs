//! 单实例交接：从资源管理器双击一个文本文件时，如果这个 exe 已经有一个实例在跑，
//! 就把路径递给那个实例开成新页签，自己直接退出，而不是再多开一扇窗口。
//!
//! 三条腿（非 Windows 上整套退化成「照常开自己的窗口」）：
//!
//! - **认领**：一个以 exe 指纹命名的 mutex。命名内核对象在会话内全局可见，谁先建
//!   谁就是主实例，句柄一直握到进程退出，所以它天然就是「有没有实例在跑」的开关。
//! - **传话**：主实例起一个 message-only 窗口（不在桌面、不在任务栏），专门的线程
//!   泵消息；第二实例把路径装进 `WM_COPYDATA` 发过去。选 `WM_COPYDATA` 而不是自己
//!   开端口：系统负责把那段内存搬过进程边界，同会话、同用户，不占端口也不listen外界。
//! - **收件箱**：路径落到 [`Inbox`]，`EasyEditorApp::draw` 每帧取空交给 `open_file`。
//!   UI 侧的改动全在这一处，接收线程碰不到任何界面状态。
//!
//! 刻意**只接管带文件路径的启动**：不带参数再开一次，仍是另开一扇窗口。想同时开
//! 两份编辑器（对比两个文件）这条路一直留着。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 这次启动的下场。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// mutex 归我：开自己的窗口，并且开始接收后续启动递来的路径。
    Primary,
    /// 路径已经递给主实例，本进程可以直接退出。
    HandedOff,
    /// 照常开自己的窗口：没带路径、抢不到主实例的窗口、或者压根不在 Windows 上。
    OwnWindow,
}

/// 收件箱：接收线程往里放，UI 帧取走。
///
/// 测试直接往这里塞路径，于是不用真起第二个进程也能验「交接的路径开成了页签」。
#[derive(Default)]
pub struct Inbox {
    paths: Mutex<Vec<PathBuf>>,
}

impl Inbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 接收线程（和测试）报名入口。
    pub fn push(&self, path: PathBuf) {
        self.lock().push(path);
    }

    /// 一次取空。取完就忘，下一帧不会重复开同一个页签。
    pub fn take(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *self.lock())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<PathBuf>> {
        self.paths.lock().expect("收件箱锁不中毒")
    }
}

/// 抢没抢到主实例、递没递出去、带没带路径 → 这次启动该干什么。
///
/// 规则拆成纯函数：真机上要核对它得同时开两个进程，这里钉住的是判断本身。
fn decide(claimed: bool, delivered: bool, has_target: bool) -> Role {
    if claimed {
        // 我就是主实例，路径留给自己开
        Role::Primary
    } else if delivered && has_target {
        Role::HandedOff
    } else {
        Role::OwnWindow
    }
}

/// 这次启动要不要退出，能不能只看退出码判断。
///
/// 交接成功是唯一「本进程不该开窗口」的情形，其余一律照常启动——包括抢不到主实例、
/// 投递超时、甚至取不到自身路径。宁可多开一扇窗口，也不能让用户双击了没反应。
pub fn ends_process(role: Role) -> bool {
    role == Role::HandedOff
}

/// 这个 exe 的实例指纹；取不到自身路径就放弃交接（退回各开各的窗口）。
fn instance_key() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    // 同一份 exe 有好几种写法（大小写、`\\?\` 前缀、符号链接），先规范化再哈希，
    // 不然「双击图标」和「命令行带全路径」会被当成两个不同的程序。
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Some(key_of(&exe))
}

/// 路径 → 16 位十六进制指纹。mutex 名和窗口类名都从它派生。
fn key_of(exe: &Path) -> String {
    let normalized = exe.to_string_lossy().replace('/', "\\").to_lowercase();
    let normalized = normalized.strip_prefix(r"\\?\").unwrap_or(&normalized);
    format!("{:016x}", fnv1a64(normalized.as_bytes()))
}

fn mutex_name(key: &str) -> String {
    // `Local\` = 当前登录会话。换成别的用户登录时各开各的编辑器，互不打扰。
    format!(r"Local\EasyEditor.{key}")
}

fn class_name(key: &str) -> String {
    format!("EasyEditor.Handoff.{key}")
}

/// FNV-1a。十几行、零依赖，够把「哪份 exe」区分开就行，不当防伪用。
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 相对路径转绝对：主实例的当前目录和双击时的目录八成不一样，
/// 直接把 `notes.txt` 递过去会让它去错的目录里找。
fn as_absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `EASY_EDITOR_NEW_WINDOW=1`：明知旁边已经有一扇窗口，这一趟仍要自己开一扇。
///
/// 交接做不到、或干脆不想让它做的时候用（验证脚本要盯住某个具体进程就属于这类）。
#[cfg(windows)]
fn forced_new_window() -> bool {
    crate::config::env_flag("NEW_WINDOW")
}

/// `main` 里最早问一次：这一趟是自己开窗口，还是把路径递出去就收工。
#[cfg(windows)]
pub fn launch(target: Option<&Path>) -> Role {
    // 强开新窗口时连 mutex 都不认领：这一份不是主实例，也不该接别人的投递。
    if forced_new_window() {
        return Role::OwnWindow;
    }
    let Some(key) = instance_key() else {
        return Role::OwnWindow;
    };
    // 空手启动也先认领：这样「双击进来的文件」总是落到最早打开的那扇窗口里。
    if win::claim(&mutex_name(&key)) {
        return decide(true, false, target.is_some());
    }
    let delivered = match target {
        Some(path) => win::deliver(&key, &as_absolute(path)),
        None => false,
    };
    decide(false, delivered, target.is_some())
}

#[cfg(not(windows))]
pub fn launch(_target: Option<&Path>) -> Role {
    Role::OwnWindow
}

/// 主实例开始接收。只有 `Role::Primary` 会真的起线程，调用点不用分支。
///
/// `main_hwnd` 用来把主窗口从最小化里拉出来、尝试带到前台；无头测试里是 `None`。
#[cfg(windows)]
pub fn listen(role: Role, inbox: Arc<Inbox>, ctx: &egui::Context, main_hwnd: Option<isize>) {
    if role != Role::Primary {
        return;
    }
    let Some(key) = instance_key() else { return };
    let ctx = ctx.clone();
    let main = main_hwnd.unwrap_or(0);
    std::thread::Builder::new()
        .name("easy-editor-handoff".into())
        .spawn(move || win::pump(&key, inbox, ctx, main))
        // 线程起不来就退回「双击各开各的窗口」：这点退化远好过编辑器打不开。
        .ok();
}

#[cfg(not(windows))]
pub fn listen(_role: Role, _inbox: Arc<Inbox>, _ctx: &egui::Context, _main_hwnd: Option<isize>) {}

#[cfg(windows)]
mod win {
    use super::{class_name, Inbox};
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(attributes: *mut c_void, initial_owner: i32, name: *const u16) -> Handle;
        fn GetLastError() -> u32;
        fn GetModuleHandleW(name: *const u16) -> Handle;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassExW(class: *const WndClassEx) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Handle,
            menu: Handle,
            instance: Handle,
            param: *mut c_void,
        ) -> Handle;
        fn FindWindowExW(parent: Handle, child_after: Handle, class: *const u16, title: *const u16) -> Handle;
        fn SendMessageTimeoutW(
            hwnd: Handle,
            msg: u32,
            w_param: usize,
            l_param: *const CopyData,
            flags: u32,
            timeout_ms: u32,
            result: *mut usize,
        ) -> usize;
        fn GetMessageW(msg: *mut Msg, hwnd: Handle, first: u32, last: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> i32;
        fn DefWindowProcW(hwnd: Handle, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn PostQuitMessage(code: i32);
        fn ShowWindow(hwnd: Handle, command: i32) -> i32;
        fn IsIconic(hwnd: Handle) -> i32;
        fn SetForegroundWindow(hwnd: Handle) -> i32;
    }

    const WM_DESTROY: u32 = 0x0002;
    const WM_COPYDATA: u32 = 0x004A;
    /// message-only 窗口的假父亲：这样建出来的窗口不显示、不参与桌面，只收消息。
    const HWND_MESSAGE: Handle = -3isize as Handle;
    const SW_RESTORE: i32 = 9;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    /// 对方窗口挂了就别等，免得把资源管理器的打开动作一起拖死。
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    /// 载荷标记：这个窗口以后还可能收到别的消息，认标记再认领，别吞下不相干的。
    const PATH_TAG: usize = 0x45455F48;

    /// 主实例窗口还没建好时（它刚抢到 mutex，正在起 GL 上下文）多等几轮。
    /// 这三个数被 `delivery_gives_up_quickly` 盯着，所以得让外面的测试模块看得见。
    pub(super) const FIND_RETRIES: u32 = 8;
    pub(super) const FIND_WAIT: Duration = Duration::from_millis(80);
    /// 单条消息最多等 1 秒：主实例卡住时直接判投递失败。
    pub(super) const SEND_TIMEOUT: u32 = 1000;

    #[repr(C)]
    struct WndClassEx {
        cb_size: u32,
        style: u32,
        wnd_proc: Option<WndProc>,
        cls_extra: i32,
        wnd_extra: i32,
        instance: Handle,
        icon: Handle,
        cursor: Handle,
        background: Handle,
        menu_name: *const u16,
        class_name: *const u16,
        small_icon: Handle,
    }

    type WndProc = unsafe extern "system" fn(hwnd: Handle, msg: u32, w_param: usize, l_param: isize) -> isize;

    /// `COPYDATASTRUCT`。`cb_data` 后面那 4 字节是系统自己补的填充，照 C 的字段顺序写就行。
    #[repr(C)]
    struct CopyData {
        tag: usize,
        len: u32,
        data: *const c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Handle,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        private: u32,
    }

    // 手写结构体一旦和 C 头文件错位，坏法是想不通的越界。x64 上把尺寸钉死。
    const _: () = assert!(std::mem::size_of::<WndClassEx>() == 80);
    const _: () = assert!(std::mem::size_of::<CopyData>() == 24);
    const _: () = assert!(std::mem::size_of::<Msg>() == 48);

    /// `wndproc` 拿不到捕获变量（它是 C 函数指针），本进程只有这么一扇交接窗口，
    /// 处理器挂在全局上最省事。
    #[derive(Clone)]
    struct State {
        inbox: Arc<Inbox>,
        ctx: egui::Context,
        main: isize,
    }

    static STATE: Mutex<Option<State>> = Mutex::new(None);

    /// Win32 的宽字符串：UTF-16 带结尾 NUL。
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 宽字符串 → 路径。结尾的 NUL（以及 `cbData` 凑出来的半个单元）丢掉再看编码；
    /// 全空就当没解出来，宁可让对端报「不认这条」。
    fn from_wide(units: &[u16]) -> Option<PathBuf> {
        let end = units.iter().rposition(|unit| *unit != 0)? + 1;
        String::from_utf16(&units[..end]).ok().map(PathBuf::from)
    }

    /// 建（或打开已有的）mutex。返回「我是不是第一个」。
    pub fn claim(name: &str) -> bool {
        let name = wide(name);
        // SAFETY: `name` 活到本次调用结束；句柄故意不关，它活着才代表这个实例活着。
        // 关闭反而错了——那样第二个实例就能抢先认领。
        let handle = unsafe { CreateMutexW(null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        (unsafe { GetLastError() }) != ERROR_ALREADY_EXISTS
    }

    /// 把路径递给主实例。返回它有没有认下这条消息。
    pub fn deliver(key: &str, path: &Path) -> bool {
        let class = wide(&class_name(key));
        let body = wide(&path.to_string_lossy());
        for _ in 0..FIND_RETRIES {
            // SAFETY: 下面两个缓冲都活到本函数结束。
            let hwnd = unsafe { FindWindowExW(HWND_MESSAGE, null_mut(), class.as_ptr(), null()) };
            if hwnd.is_null() {
                std::thread::sleep(FIND_WAIT);
                continue;
            }
            let copy = CopyData {
                tag: PATH_TAG,
                len: (body.len() * std::mem::size_of::<u16>()) as u32,
                data: body.as_ptr() as *const c_void,
            };
            let mut result = 0usize;
            let sent = unsafe {
                SendMessageTimeoutW(
                    hwnd,
                    WM_COPYDATA,
                    0,
                    &copy,
                    SMTO_ABORTIFHUNG,
                    SEND_TIMEOUT,
                    &mut result,
                )
            };
            // `SendMessageTimeoutW` 返回 0 = 超时或出错；对端 wndproc 认下这条会回 1。
            return sent != 0 && result != 0;
        }
        // 重试到头都没找到窗口：主实例大概已经退了，或者正卡在启动里。
        false
    }

    /// 建隐藏窗口并一直泵消息。这个函数不返回——它待在自己那条线程上直到进程结束。
    pub fn pump(key: &str, inbox: Arc<Inbox>, ctx: egui::Context, main: isize) {
        let class = wide(&class_name(key));
        unsafe {
            let instance = GetModuleHandleW(null());
            let mut class_ex: WndClassEx = std::mem::zeroed();
            class_ex.cb_size = std::mem::size_of::<WndClassEx>() as u32;
            class_ex.wnd_proc = Some(wndproc);
            class_ex.instance = instance;
            class_ex.class_name = class.as_ptr();
            if RegisterClassExW(&class_ex) == 0 {
                return;
            }
            // 窗口一存在就可能收到消息，处理器得先挂上。
            *STATE.lock().expect("交接状态锁不中毒") = Some(State { inbox, ctx, main });
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                instance,
                null_mut(),
            );
            if hwnd.is_null() {
                return;
            }
            let mut msg: Msg = std::mem::zeroed();
            // GetMessageW：0 = 收到 WM_QUIT，-1 = 出错。两种都收线程。
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: Handle,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        if msg == WM_COPYDATA {
            let copy = &*(l_param as *const CopyData);
            if copy.tag == PATH_TAG {
                let units =
                    std::slice::from_raw_parts(copy.data as *const u16, (copy.len as usize) / 2);
                if let Some(path) = from_wide(units) {
                    // 锁只在取出 `Arc` 的那一下握着，`open_file` 在 UI 帧里跑。
                    if let Some(state) = STATE.lock().expect("交接状态锁不中毒").clone() {
                        state.inbox.push(path);
                        state.ctx.request_repaint();
                        raise(state.main);
                    }
                    return 1;
                }
            }
            // 标记不对、解不出路径：原样交回默认处理，别吞掉别人的消息。
        } else if msg == WM_DESTROY {
            PostQuitMessage(0);
            return 0;
        }
        DefWindowProcW(hwnd, msg, w_param, l_param)
    }

    /// 把主窗口从最小化里拉出来，再试着带到前台。
    ///
    /// 前台归属由系统说了算，抢不到时它会自己把任务栏图标闪一下——那已经是合适的提示，
    /// 不必硬抢。
    fn raise(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let hwnd = hwnd as Handle;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a64_matches_the_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    /// 同一份 exe 的不同写法必须算出同一个指纹，否则「双击图标」和「命令行带全路径」
    /// 会各开一扇窗口。
    #[test]
    fn key_of_ignores_case_separators_and_verbatim_prefix() {
        let want = key_of(Path::new(r"C:\Tools\EasyEditor.exe"));
        assert_eq!(key_of(Path::new(r"c:\tools\easyeditor.exe")), want);
        assert_eq!(key_of(Path::new(r"C:/Tools/EasyEditor.exe")), want);
        assert_eq!(key_of(Path::new(r"\\?\C:\Tools\EasyEditor.exe")), want);
    }

    #[test]
    fn key_of_separates_different_builds() {
        let release = key_of(Path::new(r"D:\Codes\easy-editor\target\release\easy-editor.exe"));
        let debug = key_of(Path::new(r"D:\Codes\easy-editor\target\debug\easy-editor.exe"));
        assert_ne!(release, debug);
        assert_eq!(release.len(), 16);
        // mutex 名和窗口类名都从同一个指纹派生，两份构建互不抢交接。
        assert_ne!(mutex_name(&release), mutex_name(&debug));
        assert_ne!(class_name(&release), class_name(&debug));
    }

    #[test]
    fn inbox_drains_in_order_and_only_once() {
        let inbox = Inbox::new();
        assert!(inbox.take().is_empty());
        inbox.push(PathBuf::from(r"C:\a.txt"));
        inbox.push(PathBuf::from(r"C:\b.txt"));
        assert_eq!(
            inbox.take(),
            vec![PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\b.txt")]
        );
        assert!(inbox.take().is_empty());
    }

    /// 交接规则：只有「不是主实例 + 带了路径 + 确实递到了」才让自己退出。
    /// 任何一环不确定都照旧开窗口——宁可多开一扇，不能双击了没反应。
    #[test]
    fn only_a_successful_delivery_ends_the_secondary_process() {
        assert_eq!(decide(true, false, true), Role::Primary);
        assert_eq!(decide(true, false, false), Role::Primary);
        assert_eq!(decide(false, true, true), Role::HandedOff);
        assert_eq!(decide(false, true, false), Role::OwnWindow);
        assert_eq!(decide(false, false, true), Role::OwnWindow);
        assert_eq!(decide(false, false, false), Role::OwnWindow);
    }

    #[test]
    fn relative_paths_are_made_absolute_before_delivery() {
        let joined = as_absolute(Path::new("notes.txt"));
        assert!(joined.is_absolute(), "{joined:?} 还是相对的");
        assert!(joined.ends_with("notes.txt"));
        // 已经绝对的路径原样保留（`\\?\` 那种例外，交给系统判断）
        let abs = Path::new(r"C:\Users\me\notes.txt");
        assert!(as_absolute(abs).ends_with(r"notes.txt"));
    }

    /// 交接窗口只存在几秒钟就会被找到，等太久是在拖住用户的双击：
    /// 重试预算加起来必须短于「人以为点没点上、于是再点一次」的时间。
    #[cfg(windows)]
    #[test]
    fn delivery_gives_up_quickly() {
        let budget =
            win::FIND_RETRIES * win::FIND_WAIT + std::time::Duration::from_millis(win::SEND_TIMEOUT as u64);
        assert!(
            budget.as_millis() <= 3000,
            "投递最多花 {}，太久了",
            budget.as_millis()
        );
    }

    #[test]
    fn names_are_scoped_to_this_program_and_this_session() {
        let key = key_of(Path::new(r"C:\tools\easy.exe"));
        // `Local\` = 当前登录会话：换用户登录各开各的，互不交接
        assert_eq!(mutex_name(&key), format!(r"Local\EasyEditor.{key}"));
        assert!(class_name(&key).starts_with("EasyEditor.Handoff."));
        // mutex 名限长、类名不限，两处都留出前缀余量
        assert!(mutex_name(&key).len() < 260);
    }
}
