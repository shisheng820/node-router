type Bool = i32;
type Dword = u32;

const CTRL_C_EVENT: Dword = 0;
const CTRL_BREAK_EVENT: Dword = 1;

unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(Dword) -> Bool>,
        add: Bool,
    ) -> Bool;
}

unsafe extern "system" fn ignore_ctrl_c(ctrl_type: Dword) -> Bool {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => 1,
        _ => 0,
    }
}

/// Ignore CTRL_C_EVENT and CTRL_BREAK_EVENT in the parent router process so
/// the spawned child (e.g. Node REPL or dev server) receives the signal and
/// exits cleanly without the router terminating prematurely.
pub fn install_ctrl_handler() {
    unsafe {
        SetConsoleCtrlHandler(Some(ignore_ctrl_c), 1);
    }
}
