use std::env;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use pantry::accounts::Accounts;
use pantry::bot::Bot;
use pantry::config;
use pantry::http::UreqHttpClient;
use pantry::intent;
use pantry::logs;
use pantry::moved;
use pantry::orders;
use pantry::shop::{self, ZeptoFactory};
use pantry::speech::{Transcribe, WhisperTranscriber};
use pantry::telegram::Telegram;

fn main() -> ExitCode {
    let level = env::var("LOG_LEVEL").unwrap_or_default();
    logs::setup(if level.is_empty() { "INFO" } else { &level });

    let args: Vec<String> = env::args().skip(1).collect();
    if let [cmd, audio_path] = args.as_slice()
        && cmd == "transcribe"
    {
        let model = env::var("WHISPER_MODEL").unwrap_or_else(|_| "small".to_string());
        let dir = env::var("WHISPER_DIR").unwrap_or_else(|_| "/opt/whisper".to_string());
        return match WhisperTranscriber::new(model, dir).transcribe(Path::new(audio_path), &[]) {
            Ok(text) => {
                if !text.is_empty() {
                    println!("{text}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }

    let cfg = match config::load() {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    match args.as_slice() {
        [cmd] if cmd == "moved" => {
            let old_token = match env::var("OLD_TELEGRAM_BOT_TOKEN") {
                Ok(t) if !t.trim().is_empty() => t,
                _ => {
                    eprintln!("OLD_TELEGRAM_BOT_TOKEN is not set");
                    return ExitCode::FAILURE;
                }
            };
            let http = Arc::new(UreqHttpClient::new());
            let old = Telegram::with_http(old_token, http.clone());
            let new = Telegram::with_http(cfg.telegram_token.clone(), http);
            let people = Accounts::new(&cfg.data_dir, cfg.admin_id).people();
            match moved::announce(&old, &new, &people) {
                Ok(summary) => {
                    println!("{summary}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        [cmd] if cmd == "check" => {
            let http = Arc::new(UreqHttpClient::new());
            if !shop::reachable(http.as_ref()) {
                eprintln!("check failed: the shop's MCP server is not reachable");
                return ExitCode::FAILURE;
            }
            println!("ok: the shop is reachable");
            if let Err(e) = intent::check(&cfg.gemini_api_key, http.as_ref()) {
                eprintln!("check failed: Gemini API is not ready: {}", e.kind());
                return ExitCode::FAILURE;
            }
            println!("ok: Gemini API is reachable");
            let factory = ZeptoFactory::new(http);
            for hh in Accounts::new(&cfg.data_dir, cfg.admin_id).all() {
                match orders::check(&hh, &factory) {
                    Ok(()) => println!("ok: account {}", hh.id),
                    Err(e) => println!("not ready: account {}: {}", hh.id, e.logged),
                }
            }
            ExitCode::SUCCESS
        }
        _ => {
            Bot::new(cfg).run();
            ExitCode::SUCCESS
        }
    }
}
