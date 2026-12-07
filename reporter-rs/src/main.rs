//! Pixel Office reporter en un solo binario: reemplaza a `auto-launch.ps1`
//! (vigía: instancia única + arranca/detiene al reporter según si corre Claude Code)
//! y a `pixel-office-reporter.js` (el reporter en sí, en `reporter.rs`).
//!
//! Uso: `pixel-office-reporter-rs [server-url]`
//!
//! Variables de entorno (las mismas que el reporter JS):
//!   PIXEL_OFFICE_SERVER        — WebSocket URL (default ws://pixel.lab:3300/ws/report)
//!   PIXEL_OFFICE_MACHINE_ID    — identificador de máquina (default: hostname)
//!   CODEX_SESSIONS_DIR         — carpeta de rollouts de Codex

#[cfg(windows)]
mod claude;
#[cfg(windows)]
mod codex;
#[cfg(windows)]
mod cursor;
#[cfg(windows)]
mod json;
#[cfg(windows)]
mod net;
#[cfg(windows)]
mod reporter;
#[cfg(windows)]
mod usage;
#[cfg(windows)]
mod util;
#[cfg(windows)]
mod win;

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
const MUTEX_NAME: &str = "Global\\PixelOfficeAutoLaunch";
#[cfg(windows)]
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(windows)]
const STOP_GRACE: Duration = Duration::from_secs(10);
/// Paso de espera del vigía cuando no hay reporter que atender.
const IDLE_SLEEP: Duration = Duration::from_millis(100);

/// Ctrl+C / Ctrl+Break: el ciclo principal lo ve en el próximo tick (≤ 250 ms).
#[cfg(windows)]
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Claude Code apareció: arrancar el reporter.
    Start,
    /// Claude Code dejó de correr: esperar 10 s y confirmar antes de detener.
    ConfirmStop,
    Nothing,
}

/// Transición del vigía (el `while ($true)` de `auto-launch.ps1`).
#[cfg(windows)]
fn decide(claude_running: bool, was_running: bool) -> Action {
    match (claude_running, was_running) {
        (true, false) => Action::Start,
        (false, true) => Action::ConfirmStop,
        // Con Claude vivo y el reporter arriba no hay nada que hacer: al estar en el
        // mismo proceso no existe el "reporter exited, respawning" del script.
        _ => Action::Nothing,
    }
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let usage_cfg = usage::UsageConfig::from_env();

    // Subcomandos que administran el store de cuentas /usage y salen (sin WS).
    if let Some(cmd) = args.get(1) {
        if ["--add-usage-account", "--list-usage-accounts", "--remove-usage-account"].contains(&cmd.as_str()) {
            let argv: Vec<String> = args.iter().skip(2).cloned().collect();
            match usage::run_usage_cli(&usage_cfg, cmd, &argv) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
    }

    install_ctrl_handler();
    let cfg = reporter::Config::from_env(args.get(1).cloned());
    util::log("Pixel Office auto-launcher started. Watching for Claude Code...");
    util::log(&format!("Server: {}", cfg.server_url));

    // Previene instancias duplicadas.
    let _mutex = match win::NamedMutex::acquire(MUTEX_NAME) {
        Some(m) => m,
        None => {
            println!("Already running. Exiting.");
            std::process::exit(0);
        }
    };

    run_supervisor(cfg, usage_cfg);
    std::process::exit(0);
}

#[cfg(windows)]
fn run_supervisor(cfg: reporter::Config, usage_cfg: usage::UsageConfig) {
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut was_running = false;
    let mut reporter: Option<reporter::Reporter> = None;

    while !shutdown_requested() {
        let claude_running = win::process_running("claude");
        match decide(claude_running, was_running) {
            Action::Start => {
                util::log("Claude Code detected, starting reporter...");
                reporter = Some(reporter::Reporter::start(cfg.clone(), usage_cfg.clone(), Arc::clone(&shutdown)));
                was_running = true;
            }
            Action::ConfirmStop => {
                // `Start-Sleep -Seconds 10` con el reporter todavía atendiendo.
                if !run_for(&mut reporter, STOP_GRACE) {
                    break;
                }
                if !win::process_running("claude") {
                    util::log("Claude Code stopped, shutting down reporter...");
                    if let Some(r) = reporter.as_mut() {
                        r.stop();
                    }
                    reporter = None;
                    was_running = false;
                }
            }
            Action::Nothing => {}
        }
        if !run_for(&mut reporter, CHECK_INTERVAL) {
            break;
        }
    }
    if let Some(r) = reporter.as_mut() {
        r.shutdown();
    }
}

/// Hace tick al reporter (o duerme si no hay) hasta el vencimiento o el shutdown.
#[cfg(windows)]
fn run_for(reporter: &mut Option<reporter::Reporter>, how_long: Duration) -> bool {
    let deadline = Instant::now() + how_long;
    while Instant::now() < deadline {
        match reporter {
            Some(r) => {
                if !r.tick() {
                    return false;
                }
            }
            None => std::thread::sleep(IDLE_SLEEP),
        }
        if shutdown_requested() {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}

#[cfg(windows)]
fn install_ctrl_handler() {
    use windows_sys::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT,
    };

    unsafe extern "system" fn on_ctrl(ctrl: u32) -> i32 {
        if [CTRL_C_EVENT, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT].contains(&ctrl) {
            SHUTDOWN.store(true, Ordering::Relaxed);
            1
        } else {
            0
        }
    }

    // SAFETY: rutina estática con firma de PHANDLER_ROUTINE.
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 0) };
}

#[cfg(not(windows))]
fn main() {
    eprintln!("pixel-office-reporter-rs: solo está portado para Windows (el vigía usa Win32).");
    std::process::exit(1);
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn supervisor_transitions() {
        use Action::*;
        assert_eq!(decide(false, false), Nothing, "sin Claude no pasa nada");
        assert_eq!(decide(true, false), Start, "apareció Claude: arranca");
        assert_eq!(decide(true, true), Nothing, "sigue vivo: nada");
        assert_eq!(decide(false, true), ConfirmStop, "se fue: confirmar antes de detener");
    }
}
