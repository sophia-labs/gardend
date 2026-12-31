//! Sophia: a native window onto a Sophia place.
//!
//! Two places, chosen from the Place menu and remembered between launches:
//! - **This Mac** (the default): `gardend serve`, started by the app with the UI, chat and Sophia Compute it carries
//!   (`local.rs`), so the window is self-hosted Sophia, as a person starting fresh gets it.
//! - **Hosted**: garden.sophia-labs.com (or `SOPHIA_URL`), with its own sign-in and storage.
//!
//! The window opens every other site in the default browser and saves downloads to ~/Downloads
//! (plans/2026-10-09-native-bundle.md).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod local;

use std::sync::Mutex;

use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::webview::{DownloadEvent, NewWindowResponse};
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_opener::OpenerExt;

use local::LocalCell;

const HOSTED: &str = "https://garden.sophia-labs.com/";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Hosted,
    Local,
}

struct CurrentPlace(Mutex<Place>);

fn hosted_url() -> Url {
    std::env::var("SOPHIA_URL")
        .ok()
        .and_then(|u| Url::parse(&u).ok())
        .unwrap_or_else(|| Url::parse(HOSTED).expect("the hosted address parses"))
}

/// The app's own page, shown while the local gardend starts (or says why it could not).
fn starting_url() -> Url {
    Url::parse(if cfg!(windows) { "http://tauri.localhost/" } else { "tauri://localhost/" }).expect("the app origin parses")
}

fn home(app: &AppHandle, place: Place) -> Url {
    match place {
        Place::Hosted => hosted_url(),
        Place::Local => app.state::<LocalCell>().known_link().unwrap_or_else(starting_url),
    }
}

/// Open the local place in the window once gardend is ready, without holding up the window meanwhile.
fn open_local(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let result = app.state::<LocalCell>().open(&app);
        if *app.state::<CurrentPlace>().0.lock().expect("place lock") != Place::Local {
            return;
        }
        let Some(window) = main_window(&app) else { return };
        match result {
            Ok(link) => {
                let _ = window.navigate(link);
            }
            Err(why) => {
                eprintln!("sophia: {why}");
                let words = serde_json::to_string(&why).unwrap_or_default();
                let _ = window.eval(format!("window.sophiaCouldNotStart && window.sophiaCouldNotStart({words})"));
            }
        }
    });
}

fn place_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_config_dir().ok().map(|dir| dir.join("place"))
}

fn remembered_place(app: &AppHandle) -> Place {
    match place_file(app).and_then(|p| std::fs::read_to_string(p).ok()).as_deref().map(str::trim) {
        Some("hosted") => Place::Hosted,
        _ => Place::Local,
    }
}

fn remember_place(app: &AppHandle, place: Place) {
    if let Some(path) = place_file(app) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, if place == Place::Local { "local\n" } else { "hosted\n" });
    }
}

/// A URL that belongs inside the window: either place, and the in-page schemes. Everything else is another site.
fn stays_inside(url: &Url) -> bool {
    let hosted = hosted_url();
    match url.scheme() {
        "about" | "blob" | "data" | "tauri" => true,
        "http" | "https" => {
            url.host_str() == Some("tauri.localhost")
                || (matches!(url.host_str(), Some("127.0.0.1" | "localhost")) && url.port() == Some(local::port()))
                || (url.host_str() == hosted.host_str() && url.port_or_known_default() == hosted.port_or_known_default())
        }
        _ => false,
    }
}

/// Commands from the page's own right-click menu (Shrubbery `page-menu.ts`): `sophia-shell:<command>?<key>`, read from
/// a navigation that is then refused. The key is made at each launch and given to the main frame only, so a framed
/// document (an HTML artifact, say) cannot paste the clipboard into itself or open the inspector.
const COMMAND_SCHEME: &str = "sophia-shell";

fn new_command_key() -> String {
    use std::hash::{BuildHasher, Hasher};
    // Each RandomState is keyed by the operating system's random numbers.
    let word = || std::collections::hash_map::RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", word(), word())
}

fn command_from(url: &Url, key: &str) -> Option<String> {
    (url.scheme() == COMMAND_SCHEME && url.query() == Some(key)).then(|| url.path().to_owned())
}

fn run_command(app: &AppHandle, command: String) {
    let Some(window) = main_window(app) else { return };
    // Not from inside the web view's own navigation callback.
    std::thread::spawn(move || {
        if command == "inspect" {
            window.open_devtools();
            return;
        }
        #[cfg(target_os = "macos")]
        {
            use objc2::{
                class, msg_send,
                runtime::{AnyObject, Bool},
                sel,
            };
            let action = match command.as_str() {
                "cut" => sel!(cut:),
                "copy" => sel!(copy:),
                "paste" => sel!(paste:),
                "paste-plain" => sel!(pasteAsPlainText:),
                "select-all" => sel!(selectAll:),
                _ => return,
            };
            // The same actions the Edit menu sends. NSApplication asks the web view first whether it has the action.
            let _ = window.with_webview(move |webview| unsafe {
                let view = webview.inner() as *mut AnyObject;
                let none: *mut AnyObject = std::ptr::null_mut();
                let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                let _: Bool = msg_send![app, sendAction: action, to: view, from: none];
            });
        }
    });
}

fn open_elsewhere(app: &AppHandle, url: &Url) {
    if matches!(url.scheme(), "http" | "https" | "mailto") {
        let _ = app.opener().open_url(url.as_str(), None::<&str>);
    }
}

fn main_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("main")
}

/// The local place's name: this Mac, or this computer elsewhere.
const THIS_COMPUTER: &str = if cfg!(target_os = "macos") { "This Mac" } else { "This Computer" };

fn title(place: Place) -> String {
    let app_name = if cfg!(debug_assertions) { "Sophia Dev" } else { "Sophia" };
    match place {
        Place::Hosted => app_name.to_string(),
        Place::Local => format!("{app_name} · {THIS_COMPUTER}"),
    }
}

fn go_to(app: &AppHandle, place: Place) {
    match place {
        Place::Local => {}
        // The local gardend flushes and stops; its data stays in the profile for next time.
        Place::Hosted => app.state::<LocalCell>().stop(),
    }
    *app.state::<CurrentPlace>().0.lock().expect("place lock") = place;
    remember_place(app, place);
    if let Some(menu) = app.menu() {
        for (id, on) in [("place-hosted", place == Place::Hosted), ("place-local", place == Place::Local)] {
            if let Some(item) = menu.get(id).and_then(|i| i.as_check_menuitem().cloned()) {
                let _ = item.set_checked(on);
            }
        }
    }
    if let Some(window) = main_window(app) {
        let _ = window.set_title(&title(place));
        let _ = window.navigate(home(app, place));
    }
    if place == Place::Local {
        open_local(app);
    }
}

fn menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let place = remembered_place(app);
    let menu = Menu::default(app)?;
    let host = hosted_url().host_str().unwrap_or("hosted").to_owned();
    let places = Submenu::with_items(
        app,
        "Place",
        true,
        &[
            &CheckMenuItem::with_id(app, "place-local", THIS_COMPUTER, true, place == Place::Local, None::<&str>)?,
            &CheckMenuItem::with_id(app, "place-hosted", format!("Hosted ({host})"), true, place == Place::Hosted, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(
                app,
                "local-folder",
                if cfg!(target_os = "macos") { "Show Local Data in Finder" } else { "Show Local Data" },
                true,
                None::<&str>,
            )?,
            &MenuItem::with_id(app, "local-log", "Show Log", true, None::<&str>)?,
        ],
    )?;
    let go = Submenu::with_items(
        app,
        "Go",
        true,
        &[
            &MenuItem::with_id(app, "back", "Back", true, Some(if cfg!(windows) { "Alt+Left" } else { "CmdOrCtrl+[" }))?,
            &MenuItem::with_id(app, "forward", "Forward", true, Some(if cfg!(windows) { "Alt+Right" } else { "CmdOrCtrl+]" }))?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "home", "Home", true, Some("CmdOrCtrl+Shift+H"))?,
            &MenuItem::with_id(app, "reload", "Reload", true, Some("CmdOrCtrl+R"))?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "in-browser", "Open This Page in Browser", true, Some("CmdOrCtrl+Shift+O"))?,
        ],
    )?;
    menu.append(&places)?;
    menu.append(&go)?;
    Ok(menu)
}

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .manage(LocalCell::new())
        .menu(menu)
        .on_menu_event(|app, event| {
            let window = main_window(app);
            match event.id().as_ref() {
                "place-hosted" => go_to(app, Place::Hosted),
                "place-local" => go_to(app, Place::Local),
                "local-folder" => {
                    if let Ok(dir) = local::data_dir(app) {
                        let _ = std::fs::create_dir_all(&dir);
                        let _ = app.opener().open_path(dir.to_string_lossy(), None::<&str>);
                    }
                }
                "local-log" => {
                    if let Some(log) = local::log_file() {
                        let _ = app.opener().open_path(log.to_string_lossy(), None::<&str>);
                    }
                }
                "back" => {
                    let _ = window.map(|w| w.eval(
                        "if (window.dispatchEvent(new CustomEvent('sophia-history', {detail:'back', cancelable:true}))) history.back()"
                    ));
                }
                "forward" => {
                    let _ = window.map(|w| w.eval(
                        "if (window.dispatchEvent(new CustomEvent('sophia-history', {detail:'forward', cancelable:true}))) history.forward()"
                    ));
                }
                "reload" => {
                    let _ = window.map(|w| w.eval("location.reload()"));
                }
                "home" => {
                    let place = *app.state::<CurrentPlace>().0.lock().expect("place lock");
                    let _ = window.map(|w| w.navigate(home(app, place)));
                }
                "in-browser" => {
                    if let Some(url) = window.and_then(|w| w.url().ok()) {
                        open_elsewhere(app, &url);
                    }
                }
                _ => {}
            }
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let place = remembered_place(&handle);
            app.manage(CurrentPlace(Mutex::new(place)));
            let start = match place {
                Place::Hosted => WebviewUrl::External(hosted_url()),
                Place::Local => WebviewUrl::App("index.html".into()),
            };
            let (nav_app, pop_app) = (handle.clone(), handle.clone());
            let command_key = new_command_key();
            let popup_key = command_key.clone();
            WebviewWindowBuilder::new(app, "main", start)
                .title(title(place))
                .inner_size(1280.0, 860.0)
                .min_inner_size(420.0, 360.0)
                .devtools(true)
                .initialization_script(format!(
                    "if (window === window.top) window.__SOPHIA_SHELL__ = Object.freeze({{ key: '{command_key}', windows: {} }});",
                    cfg!(windows)
                ))
                // Files dropped on the window go to the page (an import, the Files canvas), not to Tauri.
                .disable_drag_drop_handler()
                // Another site never replaces the place: it opens in the default browser.
                .on_navigation(move |url| {
                    if url.scheme() == COMMAND_SCHEME {
                        if let Some(command) = command_from(url, &command_key) {
                            run_command(&nav_app, command);
                        }
                        return false;
                    }
                    let inside = stays_inside(url);
                    if !inside {
                        open_elsewhere(&nav_app, url);
                    }
                    inside
                })
                // window.open and target=_blank: the place's own pages load here, other sites in the browser.
                .on_new_window(move |url, _features| {
                    // WebView2 sends frame navigations to a separate handler.
                    // Inspect uses a new-window request that never opens a tab.
                    if url.scheme() == COMMAND_SCHEME {
                        if command_from(&url, &popup_key).as_deref() == Some("inspect") {
                            run_command(&pop_app, "inspect".into());
                        }
                        return NewWindowResponse::Deny;
                    }
                    if stays_inside(&url) {
                        if let Some(window) = main_window(&pop_app) {
                            let _ = window.navigate(url);
                        }
                    } else {
                        open_elsewhere(&pop_app, &url);
                    }
                    NewWindowResponse::Deny
                })
                .on_download(|webview, event| {
                    if let DownloadEvent::Requested { destination, .. } = event {
                        if let (Ok(dir), Some(name)) = (webview.path().download_dir(), destination.file_name()) {
                            *destination = unique(dir.join(name));
                        }
                    }
                    true
                })
                .build()?;
            if place == Place::Local {
                open_local(&handle);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("Sophia could not start");

    app.run(|app, event| {
        if let RunEvent::Exit = event {
            app.state::<LocalCell>().stop();
        }
    });
}

/// `report.pdf`, then `report 2.pdf`, `report 3.pdf`: never overwrite a file already in Downloads.
fn unique(path: std::path::PathBuf) -> std::path::PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("download").to_owned();
    let ext = path.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    (2..).map(|n| path.with_file_name(format!("{stem} {n}{ext}"))).find(|p| !p.exists()).expect("a free name")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_needs_the_key_of_this_launch() {
        let key = new_command_key();
        assert_eq!(key.len(), 32);
        assert_ne!(key, new_command_key());
        let at = |text: String| Url::parse(&text).expect("parses");
        assert_eq!(command_from(&at(format!("sophia-shell:inspect?{key}")), &key).as_deref(), Some("inspect"));
        assert_eq!(command_from(&at("sophia-shell:paste".into()), &key), None);
        assert_eq!(command_from(&at("sophia-shell:paste?guess".into()), &key), None);
        assert_eq!(command_from(&at(format!("https://example.com/paste?{key}")), &key), None);
    }
}
