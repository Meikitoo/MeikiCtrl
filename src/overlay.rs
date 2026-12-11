// La fenêtre overlay : transparente, toujours au premier plan, traversée par les clics,
// jamais active, absente de la barre des tâches. Son contenu est posé par DirectComposition.
// En mode déplacement (F10), elle attrape la souris le temps d'être glissée où on veut.

use std::cell::Cell;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::state::OverlayCfg;

// ---- Réglages ----
const BASE_W: i32 = 460; // taille à 100 % d'échelle Windows et 100 % de taille d'overlay
const BASE_H: i32 = 320;
const MARGIN: i32 = 24; // distance au coin de l'écran
/// Mets `false` si la manette reste invisible (test de secours : l'overlay
/// ne laissera alors plus passer les clics).
const CLICK_THROUGH: bool = true;

pub struct Overlay {
    pub hwnd: HWND,
    pub width: u32,
    pub height: u32,
}

// État du glisser-déposer. La fenêtre et la boucle de l'overlay vivent sur le même thread.
thread_local! {
    static EDIT: Cell<bool> = const { Cell::new(false) };
    /// Glisser en cours : écart entre le curseur et le coin haut gauche de la fenêtre.
    static GRAB: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    /// Dernier dépôt (centre de la fenêtre), à enregistrer dans les réglages.
    static DROPPED: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    /// La souris a servi (pour fermer le mode déplacement après un moment sans rien faire).
    static TOUCHED: Cell<bool> = const { Cell::new(false) };
}

/// Position déposée à la souris depuis le dernier appel (centre, en pixels écran).
pub fn take_drop() -> Option<(i32, i32)> {
    DROPPED.with(|d| d.take())
}

/// Vrai si la souris a touché l'overlay depuis le dernier appel.
pub fn take_touched() -> bool {
    TOUCHED.with(|t| t.replace(false))
}

fn end_drag(hwnd: HWND) {
    if GRAB.with(|g| g.take()).is_some() {
        let mut r = RECT::default();
        unsafe {
            if GetWindowRect(hwnd, &mut r).is_ok() {
                DROPPED.with(|d| d.set(Some(((r.left + r.right) / 2, (r.top + r.bottom) / 2))));
            }
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let edit = EDIT.with(|e| e.get());
        match msg {
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            // MA_NOACTIVATE : ne jamais voler le focus au jeu.
            WM_MOUSEACTIVATE => LRESULT(3),
            WM_SETCURSOR if edit => {
                if let Ok(c) = LoadCursorW(None, IDC_SIZEALL) {
                    SetCursor(c);
                }
                LRESULT(1)
            }
            WM_LBUTTONDOWN if edit => {
                let mut p = POINT::default();
                let mut r = RECT::default();
                if GetCursorPos(&mut p).is_ok() && GetWindowRect(hwnd, &mut r).is_ok() {
                    GRAB.with(|g| g.set(Some((p.x - r.left, p.y - r.top))));
                    SetCapture(hwnd);
                }
                TOUCHED.with(|t| t.set(true));
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if let Some((dx, dy)) = GRAB.with(|g| g.get()) {
                    let mut p = POINT::default();
                    if GetCursorPos(&mut p).is_ok() {
                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            p.x - dx,
                            p.y - dy,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                        );
                    }
                }
                if edit {
                    TOUCHED.with(|t| t.set(true));
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                end_drag(hwnd);
                let _ = ReleaseCapture();
                LRESULT(0)
            }
            // Capture perdue (Alt+Tab pendant le glisser…) : on garde là où c'est.
            WM_CAPTURECHANGED => {
                end_drag(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Position et taille de l'overlay selon le coin choisi et la taille.
fn rect(cfg: &OverlayCfg) -> (i32, i32, i32, i32) {
    unsafe {
        let dpi = GetDpiForSystem().max(96) as f32 / 96.0;
        let w = (BASE_W as f32 * dpi * cfg.scale).round() as i32;
        let h = (BASE_H as f32 * dpi * cfg.scale).round() as i32;
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if cfg.free {
            // Position libre : centrée sur le point déposé, sans jamais sortir des écrans.
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(w);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(h);
            let x = (cfg.x - w / 2).clamp(vx, vx + vw - w);
            let y = (cfg.y - h / 2).clamp(vy, vy + vh - h);
            return (x, y, w, h);
        }
        let right = cfg.corner == 0 || cfg.corner == 2;
        let bottom = cfg.corner <= 1;
        let x = if right { work.right - w - MARGIN } else { work.left + MARGIN };
        let y = if bottom { work.bottom - h - MARGIN } else { work.top + MARGIN };
        (x, y, w, h)
    }
}

impl Overlay {
    /// Déplace / redimensionne. Renvoie true si la taille a changé (il faut recréer le rendu).
    pub fn place(&mut self, cfg: &OverlayCfg) -> bool {
        let (x, y, w, h) = rect(cfg);
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
        let resized = self.width != w as u32 || self.height != h as u32;
        self.width = w as u32;
        self.height = h as u32;
        resized
    }

    pub fn create(cfg: &OverlayCfg) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = w!("MeikiCtrlOverlay");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            if RegisterClassExW(&wc) == 0 {
                return Err(Error::from_win32());
            }

            let (x, y, w, h) = rect(cfg);

            let mut ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
            if CLICK_THROUGH {
                ex |= WS_EX_LAYERED | WS_EX_TRANSPARENT;
            }

            let hwnd = CreateWindowExW(
                ex,
                class,
                w!("MeikiCtrl"),
                WS_POPUP,
                x,
                y,
                w,
                h,
                None,
                None,
                instance,
                None,
            )?;

            if CLICK_THROUGH {
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            Ok(Self { hwnd, width: w as u32, height: h as u32 })
        }
    }

    /// Mode déplacement : l'overlay attrape la souris (on, curseur « déplacer »)
    /// ou redevient traversé par les clics (off).
    pub fn set_edit(&self, on: bool) {
        EDIT.with(|e| e.set(on));
        if !on {
            end_drag(self.hwnd);
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        if !CLICK_THROUGH {
            return;
        }
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let t = WS_EX_TRANSPARENT.0 as isize;
            let ex = if on { ex & !t } else { ex | t };
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex);
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn set_visible(&self, v: bool) {
        unsafe {
            let _ = ShowWindow(self.hwnd, if v { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }

    pub fn reassert_topmost(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}
