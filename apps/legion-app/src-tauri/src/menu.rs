//! The macOS menu bar. Windows and Linux have no bar to fill, so there the page answers the same
//! shortcuts itself (`apps/ui/lib/desktop-shell.js`), and both end in the same page commands.

use tauri::menu::{
    AboutMetadata, HELP_SUBMENU_ID, Menu, MenuItem, PredefinedMenuItem, Submenu, WINDOW_SUBMENU_ID,
};
use tauri::{AppHandle, Emitter, Runtime};

/// Event that carries the chosen command to the page.
const EVENT_MENU: &str = "legion://menu";

/// Commands the page carries out: id, title, shortcut. `None` is a line between groups.
const APP: [Option<(&str, &str, Option<&str>)>; 2] = [
    Some(("settings", "Settings…", Some("CmdOrCtrl+,"))),
    Some(("updates", "Check for Updates…", None)),
];
const VIEW: [Option<(&str, &str, Option<&str>)>; 10] = [
    Some(("jump", "Jump to…", Some("CmdOrCtrl+K"))),
    None,
    Some(("machines", "Machines", Some("CmdOrCtrl+1"))),
    Some(("files", "Files", Some("CmdOrCtrl+2"))),
    Some(("activity", "Activity", Some("CmdOrCtrl+3"))),
    Some(("actions", "Actions", Some("CmdOrCtrl+4"))),
    None,
    Some(("zoom-in", "Larger", Some("CmdOrCtrl+="))),
    Some(("zoom-out", "Smaller", Some("CmdOrCtrl+-"))),
    Some(("zoom-reset", "Normal Size", Some("CmdOrCtrl+0"))),
];

fn append<R: Runtime>(
    app: &AppHandle<R>,
    menu: &Submenu<R>,
    items: &[Option<(&str, &str, Option<&str>)>],
) -> tauri::Result<()> {
    for item in items {
        match item {
            Some((id, title, keys)) => {
                menu.append(&MenuItem::with_id(app, *id, title, true, *keys)?)?;
            }
            None => menu.append(&PredefinedMenuItem::separator(app)?)?,
        }
    }
    Ok(())
}

/// Builds the menu bar.
pub(crate) fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let line = || PredefinedMenuItem::separator(app);
    let about = AboutMetadata {
        name: Some("Legion".to_owned()),
        version: Some(app.package_info().version.to_string()),
        ..AboutMetadata::default()
    };

    let legion = Submenu::new(app, "Legion", true)?;
    legion.append(&PredefinedMenuItem::about(app, None, Some(about))?)?;
    legion.append(&line()?)?;
    append(app, &legion, &APP)?;
    legion.append_items(&[
        &line()?,
        &PredefinedMenuItem::services(app, None)?,
        &line()?,
        &PredefinedMenuItem::hide(app, None)?,
        &PredefinedMenuItem::hide_others(app, None)?,
        &PredefinedMenuItem::show_all(app, None)?,
        &line()?,
        &PredefinedMenuItem::quit(app, None)?,
    ])?;

    let file = Submenu::new(app, "File", true)?;
    append(app, &file, &[Some(("pair", "Pair a Machine…", None)), None])?;
    file.append(&PredefinedMenuItem::close_window(app, None)?)?;

    let edit = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &line()?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;

    let view = Submenu::new(app, "View", true)?;
    append(app, &view, &VIEW)?;
    view.append_items(&[&line()?, &PredefinedMenuItem::fullscreen(app, None)?])?;

    let window = Submenu::with_id_and_items(
        app,
        WINDOW_SUBMENU_ID,
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(app, None)?,
            &PredefinedMenuItem::maximize(app, None)?,
        ],
    )?;
    // Empty on purpose: macOS puts its search of the menus there.
    let help = Submenu::with_id(app, HELP_SUBMENU_ID, "Help", true)?;

    Menu::with_items(app, &[&legion, &file, &edit, &view, &window, &help])
}

/// Hands a chosen item to the page.
pub(crate) fn chosen<R: Runtime>(app: &AppHandle<R>, id: &str) {
    let _ = app.emit(EVENT_MENU, id);
}
