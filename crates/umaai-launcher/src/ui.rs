//! 启动器共享底座：错误类型、路径结构、终端上色与控制台能力。
//!
//! 菜单、自检、数据更新与程序更新都只依赖这里，互相之间不再经由 `app` 取类型，
//! 避免「谁都能引用 app」导致的模块环。

use std::io::{self, Write};
use std::path::PathBuf;

/// 本 crate 的错误类型（不引第三方 error 库）
pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// 以文本构造启动器错误（用于无底层 IO 错误的语义失败）
pub(crate) fn fail(message: impl Into<String>) -> Box<dyn std::error::Error> {
    io::Error::other(message.into()).into()
}

/// 启动器解析出的全部路径（固定结构，避免裸元组）
pub(crate) struct Paths {
    /// 安装根：exe 所在目录，也是子进程 cwd（`data/` 在此）
    pub(crate) install_dir: PathBuf,
    /// 核心 CLI 可执行文件
    pub(crate) core_exe: PathBuf,
    /// 小黑板可执行文件（同目录，缺失时启动项报错）
    pub(crate) ura_exe: PathBuf,
    /// `--root` 指向的游戏根，找不到为 `None`
    pub(crate) game_root: Option<PathBuf>,
}

/// Windows 控制台 UTF-8 代码页 / 窗口标题 / VT 转义 / 清屏（非 Windows 走空实现，保 Linux CI 四门）
#[cfg(windows)]
pub(crate) mod console {
    /// 控制台字符坐标
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Coord {
        x: i16,
        y: i16,
    }

    /// 控制台矩形（仅用于取缓冲区信息）
    #[repr(C)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }

    /// `CONSOLE_SCREEN_BUFFER_INFO`
    #[repr(C)]
    struct ScreenBufferInfo {
        size: Coord,
        cursor: Coord,
        attributes: u16,
        window: SmallRect,
        max_window: Coord,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCP(code: u32) -> i32;
        fn SetConsoleOutputCP(code: u32) -> i32;
        fn SetConsoleTitleW(title: *const u16) -> i32;
        fn GetStdHandle(std: u32) -> isize;
        fn GetConsoleMode(handle: isize, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: isize, mode: u32) -> i32;
        fn GetConsoleScreenBufferInfo(handle: isize, info: *mut ScreenBufferInfo) -> i32;
        fn FillConsoleOutputCharacterW(handle: isize, ch: u16, len: u32, at: Coord, written: *mut u32) -> i32;
        fn SetConsoleCursorPosition(handle: isize, at: Coord) -> i32;
    }

    /// 标准输出句柄编号（`(DWORD)-11`）
    const STD_OUTPUT_HANDLE: u32 = 0u32.wrapping_sub(11);
    /// 启用 VT 转义序列（Windows 10 起支持）
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    /// 切 UTF-8 代码页并尝试开启 VT 上色；返回 VT 是否可用
    pub fn setup() -> bool {
        const CP_UTF8: u32 = 65001;
        // SAFETY: 三个调用只改控制台自身状态，无指针与生命周期约束。
        unsafe {
            let _ = SetConsoleCP(CP_UTF8);
            let _ = SetConsoleOutputCP(CP_UTF8);
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0u32;
            GetConsoleMode(handle, &mut mode) != 0
                && SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
        }
    }

    /// 设置控制台窗口标题，避免标题栏显示成 exe 路径
    pub fn set_title(title: &str) {
        let wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` 以 0 结尾且在本调用期间有效。
        unsafe {
            let _ = SetConsoleTitleW(wide.as_ptr());
        }
    }

    /// 用空格填满整个缓冲区并把光标归位（VT 不可用时的清屏兜底）
    pub fn clear() {
        // SAFETY: 缓冲区信息来自系统调用；填充长度取自该信息，坐标为原点。
        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut info: ScreenBufferInfo = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(handle, &mut info) == 0 {
                return;
            }
            let cells = u32::from(info.size.x.max(0) as u16) * u32::from(info.size.y.max(0) as u16);
            let origin = Coord { x: 0, y: 0 };
            let mut written = 0u32;
            let _ = FillConsoleOutputCharacterW(handle, u16::from(b' '), cells, origin, &mut written);
            let _ = SetConsoleCursorPosition(handle, origin);
        }
    }
}

/// 非 Windows：标题为空实现，上色只在真终端里开（避免重定向输出混入转义）
#[cfg(not(windows))]
pub(crate) mod console {
    use std::io::IsTerminal;

    /// 空实现；VT 能力按「是否真终端」判定
    pub fn setup() -> bool {
        std::io::stdout().is_terminal()
    }

    /// 空实现
    pub fn set_title(_title: &str) {}

    /// 真终端里用 VT 清屏；重定向输出时不动，避免脚本日志混入转义
    pub fn clear() {
        if std::io::stdout().is_terminal() {
            print!("\u{1b}[2J\u{1b}[H");
        }
    }
}

/// 终端上色：VT 不可用时全部退化为原文，老 conhost 不出转义残留
pub(crate) struct Paint {
    /// 是否允许写 SGR 序列
    vt: bool,
}

impl Paint {
    /// 按控制台能力构造
    pub(crate) fn new(vt: bool) -> Self {
        Self { vt }
    }

    /// 用 SGR 代码包裹文本；不可用时原样返回
    pub(crate) fn with(&self, sgr: &str, text: &str) -> String {
        if self.vt {
            format!("\u{1b}[{sgr}m{text}\u{1b}[0m")
        } else {
            text.to_string()
        }
    }

    /// 标题粗体
    pub(crate) fn bold(&self, text: &str) -> String {
        self.with("1", text)
    }

    /// 分隔线等弱化元素
    pub(crate) fn dim(&self, text: &str) -> String {
        self.with("2", text)
    }

    /// 就绪状态点
    pub(crate) fn green(&self, text: &str) -> String {
        self.with("32", text)
    }

    /// 缺失 / 失败状态点
    pub(crate) fn red(&self, text: &str) -> String {
        self.with("31", text)
    }

    /// 半就绪状态点（程序在位但插件目录缺失等）
    pub(crate) fn yellow(&self, text: &str) -> String {
        self.with("33", text)
    }

    /// 清屏：VT 可用走转义序列，否则交给控制台兜底
    pub(crate) fn clear(&self) {
        if self.vt {
            print!("\u{1b}[2J\u{1b}[H");
            let _ = io::stdout().flush();
        } else {
            console::clear();
        }
    }
}

/// 可执行文件文件名（Windows 带 `.exe`）
pub(crate) fn platform_exe(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}
