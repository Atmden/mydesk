// No console window for the GUI, the service or the agent.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod agent_link;
mod config;
mod gui;
mod history;
mod host;
mod ipc;
mod logging;
mod prefs;
mod update;

#[cfg(windows)]
mod agent;
#[cfg(windows)]
mod tray;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// MyDesk — удалённый рабочий стол.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Главное окно (по умолчанию).
    Gui {
        /// Запуск после обновления: дождаться закрытия прежней версии.
        #[arg(long, hide = true)]
        updated: bool,
    },
    /// Агент в пользовательском сеансе (запускается службой).
    Agent,
    /// Значок в области уведомлений (запускается службой).
    Tray,
    /// Управление службой Windows.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Скопировать программу в Program Files, установить и запустить службу
    /// (нужны права администратора).
    Install {
        /// Без сообщения о результате (обновление из окна MyDesk).
        #[arg(long, hide = true)]
        quiet: bool,
    },
    /// Остановить и удалить службу.
    Uninstall,
    /// Точка входа службы (вызывается диспетчером служб).
    Run,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command.unwrap_or(Command::Gui { updated: false }) {
        Command::Gui { updated } => gui::run(updated),
        Command::Agent => run_agent(),
        Command::Tray => run_tray(),
        Command::Service { action } => run_service(action),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e:#}");
            eprintln!("Ошибка: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run_agent() -> anyhow::Result<()> {
    agent::run()
}

#[cfg(not(windows))]
fn run_agent() -> anyhow::Result<()> {
    anyhow::bail!("агент поддерживается только в Windows")
}

#[cfg(windows)]
fn run_tray() -> anyhow::Result<()> {
    tray::run()
}

#[cfg(not(windows))]
fn run_tray() -> anyhow::Result<()> {
    anyhow::bail!("значок в трее поддерживается только в Windows")
}

#[cfg(windows)]
fn run_service(action: ServiceAction) -> anyhow::Result<()> {
    use mydesk_win::elevate::message_box;
    use mydesk_win::service;

    let logs = config::data_dir().join("logs");
    match action {
        ServiceAction::Run => {
            logging::init_file(&logs, "service");
            service::run_dispatcher()
        }
        ServiceAction::Install { quiet } => {
            logging::init_file(&logs, "install");
            let exe = std::env::current_exe()?;
            let r = service::install(&exe);
            match &r {
                _ if quiet => {}
                Ok(installed) => message_box(
                    "MyDesk",
                    &format!(
                        "Служба MyDesk установлена и запущена.\n\nПрограмма установлена в {}. \
                         Значок MyDesk появится в области уведомлений.",
                        installed.display()
                    ),
                    false,
                ),
                Err(e) => message_box(
                    "MyDesk",
                    &format!("Не удалось установить службу:\n{e:#}"),
                    true,
                ),
            }
            r.map(|_| ())
        }
        ServiceAction::Uninstall => {
            logging::init_file(&logs, "install");
            let r = service::uninstall();
            match &r {
                Ok(()) => message_box("MyDesk", "Служба MyDesk удалена.", false),
                Err(e) => message_box(
                    "MyDesk",
                    &format!("Не удалось удалить службу:\n{e:#}"),
                    true,
                ),
            }
            r
        }
    }
}

#[cfg(not(windows))]
fn run_service(_action: ServiceAction) -> anyhow::Result<()> {
    anyhow::bail!("служба поддерживается только в Windows")
}
