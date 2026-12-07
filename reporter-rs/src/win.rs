//! Llamadas Win32 mínimas: mutex con nombre, listado de procesos y Ctrl+C.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Mutex con nombre; `None` si ya estaba tomado por otra instancia.
pub struct NamedMutex(HANDLE);

impl NamedMutex {
    /// `new System.Threading.Mutex($false, $name)` + `WaitOne(0)`.
    pub fn acquire(name: &str) -> Option<NamedMutex> {
        // SAFETY: nombre válido terminado en nulo; sin ownership inicial.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide(name).as_ptr()) };
        if handle.is_null() {
            // Sin poder crear el mutex seguimos igual que si no hubiera bloqueo.
            return Some(NamedMutex(std::ptr::null_mut()));
        }
        // SAFETY: handle válido devuelto por CreateMutexW.
        let wait = unsafe { WaitForSingleObject(handle, 0) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Some(NamedMutex(handle))
        } else {
            // SAFETY: handle válido que no vamos a usar.
            unsafe { CloseHandle(handle) };
            None
        }
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle válido obtenido en `acquire`.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn exe_base_name(exe: &str) -> String {
    let stem = match exe.rfind('.') {
        Some(i) if i > 0 => &exe[..i],
        _ => exe,
    };
    stem.to_string()
}

/// `Get-Process -Name $name` (case-insensitive, sin extensión) → ¿hay alguno?
pub fn process_running(name: &str) -> bool {
    // SAFETY: snapshot de procesos; se libera el handle al final.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: snapshot y entry inicializados con su tamaño.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    let mut found = false;
    while more {
        let len = entry.szExeFile.iter().take_while(|c| **c != 0).count();
        let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
        if exe_base_name(&exe).eq_ignore_ascii_case(name) {
            found = true;
            break;
        }
        // SAFETY: mismos punteros válidos.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: handle válido del snapshot.
    unsafe { CloseHandle(snapshot) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_name_strips_last_extension() {
        assert_eq!(exe_base_name("claude.exe"), "claude");
        assert_eq!(exe_base_name("claude"), "claude");
        assert_eq!(exe_base_name("a.b.exe"), "a.b");
    }

    #[test]
    fn mutex_is_exclusive_per_name() {
        // El mutex es por hilo: otra instancia = otro hilo/proceso.
        let name = format!("Local\\PixelOfficeRsTest-{}", std::process::id());
        let holder_name = name.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = NamedMutex::acquire(&holder_name).expect("primera instancia lo toma");
            tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1500));
        });
        rx.recv().unwrap();
        assert!(NamedMutex::acquire(&name).is_none(), "segunda instancia no entra");
        holder.join().unwrap();
        assert!(NamedMutex::acquire(&name).is_some(), "liberado se puede retomar");
    }

    #[test]
    fn finds_own_process_by_exe() {
        let exe = std::env::current_exe().unwrap();
        let stem = exe.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(process_running(&stem));
        assert!(!process_running("no-existe-este-proceso-xyz"));
    }
}
