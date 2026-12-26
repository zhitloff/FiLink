// GUI-only on Windows, in debug builds too: no console window pops up next to
// the app. Logs go to `filink.log` in the config folder instead of stderr.
#![windows_subsystem = "windows"]

fn main() {
    filink_app::start();
}
