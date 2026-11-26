#![allow(linker_messages)]

pub mod activity;
mod commands;
mod error;
pub mod export;
pub mod indexer;
mod platform;
pub mod pricing;
pub mod pricing_update;
pub mod query;
pub mod source;
pub mod store;

mod startup;

#[cfg(target_os = "macos")]
use tauri::{Emitter, Manager};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(startup::StartupLock::default())
        .invoke_handler(tauri::generate_handler![
            startup::get_bootstrap_status,
            commands::get_sync_status,
            commands::get_dashboard,
            commands::get_workspaces,
            commands::get_workspace_catalog,
            commands::get_sessions,
            commands::get_models,
            commands::get_heatmap,
            commands::get_tools,
            commands::get_session_detail,
            commands::get_usage_events,
            commands::get_diagnostics,
            commands::cancel_sync,
            commands::sync_usage,
            commands::update_workspace_settings,
            commands::clear_analysis,
            commands::list_model_prices,
            commands::save_model_price,
            commands::delete_model_price,
            commands::restore_builtin_price,
            commands::preview_price_update,
            commands::apply_price_update,
            commands::export_data,
            commands::write_chart_png,
            commands::get_source_settings,
            commands::save_source_settings,
            commands::get_app_preferences,
            commands::save_app_preferences
        ]);

    #[cfg(target_os = "macos")]
    let builder = configure_macos_builder(builder);

    let app = builder
        .build(tauri::generate_context!())
        .expect("Chronolume runtime failed to build");
    app.run(|app_handle, event| {
        #[cfg(target_os = "macos")]
        if matches!(event, tauri::RunEvent::Reopen { .. }) {
            show_main_window(app_handle);
        }
        #[cfg(target_os = "windows")]
        if let tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::CloseRequested { api, .. },
            ..
        } = &event
        {
            if label == "main" {
                // DestroyWindow can synchronously re-enter Tao while WebView2 is being
                // dropped. Queue the application exit after this close callback returns.
                api.prevent_close();
                app_handle.exit(0);
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = (app_handle, event);
    });
}

#[cfg(target_os = "macos")]
fn configure_macos_builder<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};

    builder
        .menu(|app| {
            let settings = MenuItemBuilder::with_id("open-settings", "Settings…")
                .accelerator("CmdOrCtrl+,")
                .build(app)?;
            let app_menu = SubmenuBuilder::new(app, "Chronolume")
                .about_with_text("About Chronolume", None)
                .separator()
                .item(&settings)
                .separator()
                .services()
                .separator()
                .hide()
                .hide_others()
                .show_all()
                .separator()
                .quit()
                .build()?;
            let edit_menu = SubmenuBuilder::new(app, "Edit")
                .undo()
                .redo()
                .separator()
                .cut()
                .copy()
                .paste()
                .select_all()
                .build()?;
            let window_menu = SubmenuBuilder::new(app, "Window")
                .minimize()
                .maximize_with_text("Zoom")
                .separator()
                .close_window()
                .build()?;
            MenuBuilder::new(app)
                .items(&[&app_menu, &edit_menu, &window_menu])
                .build()
        })
        .on_menu_event(|app, event| {
            if event.id().as_ref() == "open-settings" {
                show_main_window(app);
                let _ = app.emit("chronolume-open-settings", ());
            }
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
}

#[cfg(target_os = "macos")]
fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}
