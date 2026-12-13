#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod business;
mod calls;
mod config;
mod details;
mod link;
mod model;
mod nav;
mod poll;
mod service;
mod sip;
mod state;
mod style;
mod telemetry;
mod voice;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--call") {
        std::process::exit(link::cli_call(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--call-phone") {
        std::process::exit(link::cli_call_phone(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--answer") {
        std::process::exit(link::cli_answer(&args[i + 1..]));
    }
    if args.iter().any(|a| a == "--test-sip") {
        let s = model::Db::load_or_sample().settings;
        let r = calls::sip_account(&s).and_then(|c| sip::check_account(&c));
        println!("{}", r.as_ref().unwrap_or_else(|e| e));
        std::process::exit(r.is_err() as i32);
    }
    if let Some(i) = args.iter().position(|a| a == "--program-info") {
        std::process::exit(link::cli_program_info(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--voice-rom") {
        std::process::exit(voice::cli_voice_rom(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--make-branding") {
        std::process::exit(voice::cli_make_branding(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--telemetry-phone") {
        std::process::exit(telemetry::cli_telemetry_phone(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--telemetry") {
        std::process::exit(telemetry::cli_telemetry(&args[i + 1..]));
    }
    let mut shot: Option<std::path::PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--screenshot" {
            if let Some(p) = args.get(i + 1) {
                shot = Some(std::path::PathBuf::from(p));
                i += 1;
            }
        } else if let Some(p) = args[i].strip_prefix("--screenshot=") {
            shot = Some(std::path::PathBuf::from(p));
        }
        i += 1;
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Payphone Network Manager")
        .with_inner_size([1100.0, 720.0])
        .with_min_inner_size([800.0, 560.0]);
    if shot.is_some() {
        viewport = viewport.with_active(false);
        #[cfg(target_os = "windows")]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    #[cfg(target_os = "macos")]
    if shot.is_some() {
        options.event_loop_builder = Some(Box::new(|b| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            b.with_activate_ignoring_other_apps(false);
        }));
    }
    eframe::run_native(
        "Payphone Network Manager",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, shot.clone())))),
    )
}
