// Interface Tauri (HTML/CSS/JS dans le dossier `ui/`, aucun Node nécessaire)
// + icône dans la zone de notification.
// Fermer la fenêtre la DÉTRUIT (la WebView s'arrête) : rien ne tourne pour l'interface en jeu.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder};

use crate::state::{Live, Settings, Shared, Sys};
use crate::stats::{DriftDay, LiveSession, SessionRec};
use crate::{hidhide, stats, system, toast};

type Sh<'a> = State<'a, Arc<Shared>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LiveOut {
    live: Live,
    sys: Sys,
    overlay: bool,
    emulation: bool,
    /// Mode déplacement de l'overlay en cours.
    overlay_edit: bool,
    /// L'overlay est à une position libre (posée à la souris) plutôt qu'à un coin.
    overlay_free: bool,
}

/// Infos en direct (interrogé ~30 fois par seconde, seulement quand la fenêtre est ouverte).
#[tauri::command]
fn get_live(state: Sh<'_>) -> LiveOut {
    LiveOut {
        live: state.live.lock().map(|l| l.clone()).unwrap_or_default(),
        sys: state.sys.lock().map(|s| s.clone()).unwrap_or_default(),
        overlay: state.overlay_visible.load(Ordering::Relaxed),
        emulation: state.emulation_on.load(Ordering::Relaxed),
        overlay_edit: state.overlay_edit.load(Ordering::Relaxed),
        overlay_free: state.settings.lock().map(|s| s.overlay.free).unwrap_or(false),
    }
}

#[tauri::command]
fn get_settings(state: Sh<'_>) -> Settings {
    state.settings.lock().map(|s| s.clone()).unwrap_or_default()
}

fn update_settings(state: &Shared, f: impl FnOnce(&mut Settings)) {
    if let Ok(mut s) = state.settings.lock() {
        f(&mut s);
        s.normalize();
        s.save();
    }
    state.apply_active();
}

#[tauri::command]
fn save_settings(state: Sh<'_>, settings: Settings) {
    let mut overlay_changed = false;
    update_settings(&state, |s| {
        // Ces deux-là sont gérés par leurs interrupteurs : on garde les valeurs actuelles.
        // La position posée à la souris est gérée par l'overlay lui-même.
        let (o, e) = (s.overlay_on, s.emulation_on);
        let (free, x, y) = (s.overlay.free, s.overlay.x, s.overlay.y);
        let mut settings = settings;
        settings.overlay.free = free;
        settings.overlay.x = x;
        settings.overlay.y = y;
        overlay_changed = s.overlay != settings.overlay;
        *s = settings;
        s.overlay_on = o;
        s.emulation_on = e;
    });
    if overlay_changed {
        state.bump_overlay();
    }
}

#[tauri::command]
fn set_overlay(state: Sh<'_>, on: bool) {
    state.overlay_visible.store(on, Ordering::Relaxed);
    update_settings(&state, |s| s.overlay_on = on);
}

/// Mode déplacement : glisser l'overlay à la souris (comme F10).
#[tauri::command]
fn set_overlay_edit(state: Sh<'_>, on: bool) {
    state.overlay_edit.store(on, Ordering::Relaxed);
}

/// Range l'overlay dans un coin (et oublie la position libre).
#[tauri::command]
fn set_overlay_corner(state: Sh<'_>, corner: u8) {
    update_settings(&state, |s| {
        s.overlay.corner = corner;
        s.overlay.free = false;
    });
    state.bump_overlay();
}

#[tauri::command]
fn set_emulation(state: Sh<'_>, on: bool) {
    state.emulation_on.store(on, Ordering::Relaxed);
    update_settings(&state, |s| s.emulation_on = on);
}

#[tauri::command]
fn recenter(state: Sh<'_>) {
    state.recenter.store(true, Ordering::Relaxed);
}

#[tauri::command]
fn set_autostart(state: Sh<'_>, on: bool) -> Result<bool, String> {
    let admin = state.settings.lock().map(|s| s.admin_mode).unwrap_or(false) && system::is_elevated();
    system::set_autostart(on, admin)?;
    let now = system::autostart_enabled();
    if let Ok(mut s) = state.sys.lock() {
        s.autostart = now;
    }
    Ok(now)
}

/// Priorité du processus, comme le réglage d'OBS : 0 normale, 1 au-dessus, 2 haute.
#[tauri::command]
fn set_process_priority(state: Sh<'_>, level: u8) {
    let level = level.min(2);
    system::set_process_priority(level);
    update_settings(&state, |s| s.process_priority = level);
}

/// Active/coupe le mode administrateur. Activé sans droits admin : MeikiCtrl se relance.
/// Renvoie un message à afficher (ou « restart » si l'appli redémarre).
#[tauri::command]
fn set_admin_mode(app: AppHandle, state: Sh<'_>, on: bool) -> Result<String, String> {
    let elevated = system::is_elevated();
    update_settings(&state, |s| s.admin_mode = on);
    if on && !elevated {
        if let Err(e) = system::relaunch_elevated() {
            update_settings(&state, |s| s.admin_mode = false);
            return Err(e);
        }
        // La nouvelle instance (admin) prend le relais : on se ferme.
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            app.exit(0);
        });
        return Ok("restart".into());
    }
    if !on {
        // Démarrage auto : on repasse sur la méthode classique (clé Run).
        if system::autostart_enabled() {
            let _ = system::set_autostart(true, false);
        }
        if elevated {
            return Ok("Le mode administrateur sera coupé au prochain lancement de MeikiCtrl.".into());
        }
    }
    Ok(String::new())
}

/// Calibrage de la dérive : stick lâché pendant 2 s, on mesure le bruit max,
/// et on règle la zone morte du profil juste au-dessus.
#[tauri::command]
async fn calibrate(state: Sh<'_>, stick: String, profile: usize) -> Result<f32, String> {
    let shared = state.inner().clone();
    if !shared.live.lock().map(|l| l.connected).unwrap_or(false) {
        return Err("Aucune manette connectée.".into());
    }
    let left = stick == "left";
    let mut max = 0f32;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(50));
        let l = shared.live.lock().map(|l| l.clone()).unwrap_or_default();
        let [x, y] = if left { l.raw_l } else { l.raw_r };
        max = max.max((x * x + y * y).sqrt());
    }
    if max > 0.45 {
        return Err("Le stick a bougé pendant la mesure : lâche-le complètement et recommence.".into());
    }
    let dz = (max * 1.2 + 0.02).clamp(0.03, 0.35);
    update_settings(&shared, |s| {
        if let Some(p) = s.profiles.get_mut(profile) {
            if left {
                p.left_deadzone = dz;
            } else {
                p.right_deadzone = dz;
            }
        }
    });
    Ok(dz)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthOut {
    hz: f32,
    avg_ms: f32,
    worst_ms: f32,
    presses: Vec<u64>,
    bounces: Vec<u32>,
    drift: Vec<DriftDay>,
    /// Les plus récentes d'abord.
    sessions: Vec<SessionRec>,
    play_minutes: f64,
    current: Option<LiveSession>,
}

/// Santé de la manette + sessions (interrogé une fois par seconde par l'interface).
#[tauri::command]
fn get_health(state: Sh<'_>) -> HealthOut {
    let tr = match state.stats.lock() {
        Ok(t) => t,
        Err(_) => {
            return HealthOut {
                hz: 0.0,
                avg_ms: 0.0,
                worst_ms: 0.0,
                presses: vec![],
                bounces: vec![],
                drift: vec![],
                sessions: vec![],
                play_minutes: 0.0,
                current: None,
            }
        }
    };
    HealthOut {
        hz: tr.hz,
        avg_ms: tr.avg_ms,
        worst_ms: tr.worst_ms,
        presses: tr.store.presses.clone(),
        bounces: tr.store.bounces.clone(),
        drift: tr.store.drift.iter().rev().take(30).rev().cloned().collect(),
        sessions: tr.store.sessions.iter().rev().take(20).cloned().collect(),
        play_minutes: tr.store.play_minutes,
        current: tr.live_session(),
    }
}

#[tauri::command]
fn reset_health(state: Sh<'_>) {
    if let Ok(mut tr) = state.stats.lock() {
        tr.reset();
    }
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    system::open_url(&url)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetupStatus {
    vigem: bool,
    hidhide: bool,
}

/// Pour l'assistant de premier lancement : pilotes installés ?
#[tauri::command]
async fn setup_status() -> SetupStatus {
    SetupStatus { vigem: system::vigem_installed(), hidhide: hidhide::installed() }
}

#[tauri::command]
fn test_toast(state: Sh<'_>) {
    if state.en() {
        toast::show("MeikiCtrl is ready", "Notifications show up here, on top of your game.");
    } else {
        toast::show("MeikiCtrl est prêt", "Les notifications s'afficheront ici, par-dessus ton jeu.");
    }
}

fn open_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    if let Err(e) = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("MeikiCtrl")
        .inner_size(1180.0, 760.0)
        .min_inner_size(960.0, 620.0)
        .build()
    {
        eprintln!("Ouverture de la fenêtre impossible : {e}");
    }
}

/// Quitter proprement : gâchettes libres et LED d'origine, stats enregistrées,
/// DualSense de nouveau visible si elle était masquée, puis fermer.
fn quit(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let st = app.state::<Arc<Shared>>();
        st.quitting.store(true, Ordering::Relaxed);
        for _ in 0..30 {
            if st.released.load(Ordering::Relaxed) || !st.live.lock().map(|l| l.connected && !l.xbox).unwrap_or(false) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stats::save_now(&st);
        hidhide::restore(&st);
        app.exit(0);
    });
}

fn toggle(st: &Shared, overlay: bool) {
    if overlay {
        let v = !st.overlay_visible.load(Ordering::Relaxed);
        st.overlay_visible.store(v, Ordering::Relaxed);
        update_settings(st, |s| s.overlay_on = v);
    } else {
        let v = !st.emulation_on.load(Ordering::Relaxed);
        st.emulation_on.store(v, Ordering::Relaxed);
        update_settings(st, |s| s.emulation_on = v);
    }
}

pub fn run(shared: Arc<Shared>) {
    let app = tauri::Builder::default()
        .manage(shared)
        .invoke_handler(tauri::generate_handler![
            get_live,
            get_settings,
            save_settings,
            set_overlay,
            set_overlay_edit,
            set_overlay_corner,
            set_emulation,
            recenter,
            set_autostart,
            set_process_priority,
            set_admin_mode,
            calibrate,
            get_health,
            reset_health,
            open_url,
            setup_status,
            test_toast
        ])
        .setup(|app| {
            let en = app.state::<Arc<Shared>>().en();
            let tr = |fr: &'static str, eng: &'static str| if en { eng } else { fr };
            let open = MenuItem::with_id(app, "open", tr("Ouvrir MeikiCtrl", "Open MeikiCtrl"), true, None::<&str>)?;
            let overlay = MenuItem::with_id(app, "overlay", tr("Overlay : afficher / cacher (F8)", "Overlay: show / hide (F8)"), true, None::<&str>)?;
            let mv = MenuItem::with_id(app, "move", tr("Overlay : déplacer à la souris (F10)", "Overlay: move with the mouse (F10)"), true, None::<&str>)?;
            let emu = MenuItem::with_id(app, "emu", tr("Émulation Xbox : activer / couper", "Xbox emulation: on / off"), true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", tr("Quitter MeikiCtrl", "Quit MeikiCtrl"), true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &overlay, &mv, &emu, &quit_item])?;

            let mut tray = TrayIconBuilder::with_id("meikictrl")
                .tooltip("MeikiCtrl")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    let st = app.state::<Arc<Shared>>();
                    match event.id.as_ref() {
                        "open" => open_main(app),
                        "overlay" => toggle(&st, true),
                        "move" => {
                            let v = !st.overlay_edit.load(Ordering::Relaxed);
                            st.overlay_edit.store(v, Ordering::Relaxed);
                        }
                        "emu" => toggle(&st, false),
                        "quit" => quit(app),
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        open_main(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            // Lancé avec Windows : on reste discret dans la zone de notification.
            if !system::start_minimized() {
                open_main(app.handle());
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("impossible de démarrer l'interface");

    app.run(|_app, event| {
        // Fermer la fenêtre ne quitte pas l'appli : elle continue dans la zone de notification.
        // Seul « Quitter » (exit avec un code) ferme vraiment.
        if let RunEvent::ExitRequested { api, code, .. } = event {
            if code.is_none() {
                api.prevent_exit();
            }
        }
    });
}
