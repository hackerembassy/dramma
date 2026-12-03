// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: MIT

slint::include_modules!();

mod cashcode;
mod cashcode_driver;
mod cat_fetch;
mod cctalk;
mod config;
mod diag_logger;
mod donation;
mod error;
mod funds;
mod health;
mod home_assistant;
mod printer;
mod receipt_render;
mod retroarch;
mod sound;
#[cfg(test)]
mod ui_tests;

use cashcode::BillEvent;
use config::Config;
use health::{Acceptor, DeviceHealth, Health};
use log::{error, info, warn};
use slint::Model;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

pub fn main() {
    let log_rx = diag_logger::init();

    info!("Starting :3");

    let skip_acceptors = std::env::args().any(|arg| arg == "--no-acceptors");
    if skip_acceptors {
        info!("⚠️  Acceptor checks disabled (--no-acceptors)");
    }

    sound::init();

    // Load config
    let config = match Config::load() {
        Ok(config) => config,
        Err(e) => {
            error!(
                "Failed to load configuration, falling back to defaults: {}",
                e
            );
            Config::default()
        }
    };

    // Loaded from disk since a prior reboot wiped any in-memory record of
    // how many times we've already tried and failed to fix this by restarting.
    let reboot_streak = health::load_reboot_streak(Path::new(health::DEFAULT_REBOOT_STATE_PATH));
    let health = Health::new_with_reboot_streak(
        Duration::from_secs(config.acceptor_restart_timeout_secs),
        reboot_streak,
    );
    // Also restored from disk, so a reboot or deploy mid-service doesn't
    // re-arm the watchdog while an acceptor is unplugged.
    let maintenance_mode =
        health::load_maintenance_mode(Path::new(health::DEFAULT_MAINTENANCE_STATE_PATH));
    if maintenance_mode {
        health.set_maintenance_mode(true);
    }

    let feature_flags = FeatureFlags::load(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
    let box_state = BoxState::load(Path::new(DEFAULT_BOX_STATE_PATH));

    let main_window = MainWindow::new().unwrap();
    main_window.set_diag_maintenance_mode(maintenance_mode);
    main_window.set_feature_space_enabled(feature_flags.space);
    main_window.set_feature_games_enabled(feature_flags.games);
    main_window.set_feature_cat_enabled(feature_flags.cat);
    main_window.set_feature_member_enabled(feature_flags.member);
    main_window.set_diag_box_amount(box_state.amount);
    main_window.set_diag_box_username(box_state.username.into());

    // Enable fullscreen mode for kiosk deployment
    main_window.window().set_fullscreen(true);

    main_window.set_diagnostics_password(
        config
            .diagnostics_password
            .clone()
            .unwrap_or_default()
            .into(),
    );

    virtual_keyboard::init(&main_window);
    autocomplete_handler::init(&main_window);
    let printer_tx = printer::init(config.printer_serial_port.clone());
    let cashcode_tx = bill_acceptor::init(&main_window, &config, health.device(Acceptor::CashCode));
    let cctalk_tx = coin_acceptor::init(&main_window, &config, cashcode_tx.clone(), &health);
    fund_fetcher::init(&main_window, &config);
    diagnostics_handler::init(
        &main_window,
        log_rx,
        cashcode_tx.clone(),
        cctalk_tx.clone(),
        printer_tx.clone(),
        config.token.clone(),
        health.clone(),
    );
    donation_handler::init(
        &main_window,
        &config,
        cashcode_tx,
        cctalk_tx,
        printer_tx.clone(),
    );
    home_assistant_handler::init(&main_window, &config);
    game_handler::init(&main_window, &config, printer_tx);
    box_payout::init(&main_window, &config);
    health_handler::init(&main_window, health, &config, skip_acceptors);
    box_payout::init(&main_window, &config);

    main_window.run().unwrap();
}

const DEFAULT_FEATURE_FLAGS_PATH: &str = "data/feature_flags.json";
const DEFAULT_BOX_STATE_PATH: &str = "data/box_state.json";

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct BoxState {
    #[serde(default)]
    amount: i32,
    #[serde(default)]
    username: String,
    #[serde(default)]
    last_payout_month: Option<String>,
}

impl BoxState {
    fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(contents) => match serde_json::from_str(&contents) {
                Ok(state) => state,
                Err(e) => {
                    warn!("Failed to parse {}: {}; using defaults", path.display(), e);
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!("Failed to read {}: {}; using defaults", path.display(), e);
                Self::default()
            }
        }
    }

    fn save(&self, path: &Path) {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            error!("Failed to create {}: {}", parent.display(), e);
            return;
        }
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                if let Err(e) = std::fs::write(path, json) {
                    error!("Failed to write {}: {}", path.display(), e);
                }
            }
            Err(e) => error!("Failed to serialize box state: {}", e),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FeatureFlags {
    #[serde(default = "default_true")]
    space: bool,
    #[serde(default = "default_true")]
    games: bool,
    #[serde(default = "default_true")]
    cat: bool,
    #[serde(default)]
    member: bool,
}

fn default_true() -> bool {
    true
}

impl Default for FeatureFlags {
    fn default() -> Self {
        Self {
            space: true,
            games: true,
            cat: true,
            member: false,
        }
    }
}

impl FeatureFlags {
    fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(contents) => match serde_json::from_str(&contents) {
                Ok(flags) => flags,
                Err(e) => {
                    warn!("Failed to parse {}: {}; using defaults", path.display(), e);
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!("Failed to read {}: {}; using defaults", path.display(), e);
                Self::default()
            }
        }
    }

    fn save(&self, path: &Path) {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            error!("Failed to create {}: {}", parent.display(), e);
            return;
        }
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                if let Err(e) = std::fs::write(path, json) {
                    error!("Failed to write {}: {}", path.display(), e);
                }
            }
            Err(e) => error!("Failed to serialize feature flags: {}", e),
        }
    }
}

mod bill_acceptor {
    use super::*;
    use slint::{Timer, TimerMode};
    use std::sync::mpsc::channel;

    pub use crate::cashcode_driver::CashCodeCommand;

    pub fn init(
        app: &MainWindow,
        config: &Config,
        health: DeviceHealth,
    ) -> Sender<CashCodeCommand> {
        let weak = app.as_weak();

        // Create a channel for bill events (from CashCode to UI)
        let (event_tx, event_rx) = channel::<BillEvent>();

        // Create a channel for control commands (from UI to CashCode)
        let (cmd_tx, cmd_rx) = channel::<CashCodeCommand>();

        // Start CashCode driver in a separate thread
        thread::spawn({
            let config = config.clone();
            move || match cashcode_driver::run(
                &config.cashcode_serial_port,
                &config.stats_db_path,
                event_tx,
                cmd_rx,
                health,
            ) {
                Ok(_) => info!("CashCode driver stopped"),
                Err(e) => error!("CashCode driver error: {}", e),
            }
        });

        // Poll for bill events and update UI
        let timer = Timer::default();
        timer.start(
            TimerMode::Repeated,
            std::time::Duration::from_millis(100),
            move || {
                if let Some(window) = weak.upgrade() {
                    // Process all pending events
                    while let Ok(event) = event_rx.try_recv() {
                        match event {
                            BillEvent::Accepted(nominal) => {
                                info!("💵 Bill accepted in UI: {} dram", nominal as i32);
                                let current = window.get_session_amount();
                                window.set_session_amount(current + nominal as i32);
                                window.set_last_added_amount(nominal as i32);
                            }
                            BillEvent::Rejected(reason) => {
                                info!("❌ Bill rejected: {}", reason);
                                window.set_diag_bill_status(LogEntry {
                                    level: 2,
                                    text: format!("Rejected: {}", reason).into(),
                                });
                                // Rejected bill still counts as insert-page activity
                                window.invoke_activity_on_insert_money();
                            }
                            BillEvent::StackerRemoved => {
                                error!("⚠️  Stacker removed!");
                                window.set_diag_bill_status(LogEntry {
                                    level: 2,
                                    text: "Stacker removed!".into(),
                                });
                            }
                            BillEvent::StackerReplaced => {
                                info!("✅ Stacker replaced");
                                window.set_diag_bill_status(LogEntry {
                                    level: 1,
                                    text: "Stacker replaced".into(),
                                });
                            }
                            BillEvent::Jam(msg) => {
                                error!("🚫 Jam: {}", msg);
                                window.set_diag_bill_status(LogEntry {
                                    level: 3,
                                    text: format!("Jam: {}", msg).into(),
                                });
                            }
                            BillEvent::Error(msg) => {
                                error!("⚠️  Error: {}", msg);
                                window.set_diag_bill_status(LogEntry {
                                    level: 3,
                                    text: format!("Error: {}", msg).into(),
                                });
                            }
                            BillEvent::Status(text, level) => {
                                window.set_diag_bill_status(LogEntry {
                                    level,
                                    text: text.into(),
                                });
                            }
                        }
                    }
                }
            },
        );
        // Keep the timer alive for the lifetime of the application
        // Otherwise the timer is dropped, the closure is dropped, and the channel receiver is dropped
        std::mem::forget(timer);

        cmd_tx
    }
}

mod coin_acceptor {
    use super::*;
    use crate::cctalk::{CoinAcceptorCommand, CoinAcceptorEvent};
    use slint::{ModelRc, Timer, TimerMode, VecModel};
    use std::sync::mpsc::channel;

    fn queue_slot_change(
        slots: &VecModel<CoinSlot>,
        commands: &Sender<CoinAcceptorCommand>,
        position: i32,
        enabled: bool,
    ) -> Result<(), String> {
        let position = u8::try_from(position)
            .ok()
            .filter(|position| (1..=16).contains(position))
            .ok_or_else(|| format!("Invalid coin slot position: {position}"))?;
        let row_index = (0..slots.row_count())
            .find(|&index| {
                slots
                    .row_data(index)
                    .is_some_and(|slot| slot.position == i32::from(position))
            })
            .ok_or_else(|| format!("Coin slot {position} is not available"))?;
        let mut slot = slots.row_data(row_index).unwrap();
        let previous_enabled = slot.enabled;
        slot.enabled = enabled;
        slot.pending = true;
        slots.set_row_data(row_index, slot.clone());

        if commands
            .send(CoinAcceptorCommand::SetSlotEnabled { position, enabled })
            .is_err()
        {
            slot.enabled = previous_enabled;
            slot.pending = false;
            slots.set_row_data(row_index, slot);
            return Err("Coin acceptor control channel is unavailable".to_string());
        }
        Ok(())
    }

    pub fn init(
        app: &MainWindow,
        config: &Config,
        cashcode_tx: Sender<bill_acceptor::CashCodeCommand>,
        health: &Health,
    ) -> Sender<CoinAcceptorCommand> {
        let weak = app.as_weak();

        let (event_tx, event_rx) = channel::<CoinAcceptorEvent>();
        let (cmd_tx, cmd_rx) = channel::<CoinAcceptorCommand>();

        let slot_model = Rc::new(VecModel::<CoinSlot>::default());
        app.set_diag_coin_slots(ModelRc::from(slot_model.clone()));

        let slot_model_toggle = slot_model.clone();
        let cmd_tx_slot = cmd_tx.clone();
        let weak_slot = app.as_weak();
        app.on_diag_toggle_coin_slot(move |position, enabled| {
            if let Err(message) =
                queue_slot_change(&slot_model_toggle, &cmd_tx_slot, position, enabled)
            {
                error!("{message}");
                if let Some(window) = weak_slot.upgrade() {
                    window.set_diag_coin_slots_available(false);
                    window.set_diag_coin_status(LogEntry {
                        level: 3,
                        text: message.into(),
                    });
                }
            }
        });

        thread::spawn({
            let serial_port = config.cctalk_serial_port.clone();
            let coin_overrides = config.cctalk_coin_overrides.clone();
            let device_health = health.device(Acceptor::CcTalk);
            move || cctalk::run(serial_port, event_tx, cmd_rx, coin_overrides, device_health)
        });

        // Drive both acceptors together and block new payments during an outage.
        let cmd_tx_start = cmd_tx.clone();
        let cashcode_tx_start = cashcode_tx.clone();
        let health_start = health.clone();
        app.on_start_accepting_money(move || {
            if !health_start.snapshot().healthy() {
                warn!("Cannot accept money while an acceptor is unavailable");
                return;
            }
            info!("📥 UI: Start accepting money (bills + coins)");
            if cashcode_tx_start
                .send(bill_acceptor::CashCodeCommand::Enable)
                .is_err()
            {
                error!("Failed to send enable command to CashCode");
            }
            if cmd_tx_start.send(CoinAcceptorCommand::Enable).is_err() {
                error!("Failed to send enable command to ccTalk coin acceptor");
            }
        });

        let cmd_tx_stop = cmd_tx.clone();
        let cashcode_tx_stop = cashcode_tx;
        app.on_stop_accepting_money(move || {
            info!("📤 UI: Stop accepting money (bills + coins)");
            if cashcode_tx_stop
                .send(bill_acceptor::CashCodeCommand::Disable)
                .is_err()
            {
                error!("Failed to send disable command to CashCode");
            }
            if cmd_tx_stop.send(CoinAcceptorCommand::Disable).is_err() {
                error!("Failed to send disable command to ccTalk coin acceptor");
            }
        });

        // Poll for coin events on the Slint timer, update diagnostics, and add
        // accepted values to the current session.
        let slot_model_events = slot_model;
        let timer = Timer::default();
        timer.start(
            TimerMode::Repeated,
            std::time::Duration::from_millis(100),
            move || {
                if let Some(window) = weak.upgrade() {
                    while let Ok(event) = event_rx.try_recv() {
                        match event {
                            CoinAcceptorEvent::Accepted(value) => {
                                info!("🪙 Coin accepted in UI: {} AMD", value);
                                let current = window.get_session_amount();
                                window.set_session_amount(current + value);
                                window.set_last_added_amount(value);
                            }
                            CoinAcceptorEvent::Error(msg) => {
                                error!("⚠️ {}", msg);
                                window.set_diag_coin_status(LogEntry {
                                    level: 2,
                                    text: msg.into(),
                                });
                            }
                            CoinAcceptorEvent::Status(text, level) => {
                                window.set_diag_coin_slots_available(level == 1);
                                window.set_diag_coin_status(LogEntry {
                                    level,
                                    text: text.into(),
                                });
                            }
                            CoinAcceptorEvent::Slots(slots) => {
                                slot_model_events.set_vec(
                                    slots
                                        .into_iter()
                                        .map(|slot| CoinSlot {
                                            position: slot.position.into(),
                                            coin_id: slot.coin_id.into(),
                                            value: slot.value,
                                            enabled: slot.enabled,
                                            pending: false,
                                        })
                                        .collect::<Vec<_>>(),
                                );
                            }
                        }
                    }
                }
            },
        );
        std::mem::forget(timer);

        cmd_tx
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn slot_model(enabled: bool) -> VecModel<CoinSlot> {
            VecModel::from(vec![CoinSlot {
                position: 6,
                coin_id: "AM1K0A".into(),
                value: 10,
                enabled,
                pending: false,
            }])
        }

        #[test]
        fn slot_toggle_marks_pending_and_sends_the_one_based_position() {
            let slots = slot_model(true);
            let (tx, rx) = channel();

            queue_slot_change(&slots, &tx, 6, false).unwrap();

            assert_eq!(
                rx.recv().unwrap(),
                CoinAcceptorCommand::SetSlotEnabled {
                    position: 6,
                    enabled: false,
                }
            );
            let slot = slots.row_data(0).unwrap();
            assert!(!slot.enabled);
            assert!(slot.pending);
        }

        #[test]
        fn failed_slot_toggle_restores_the_displayed_state() {
            let slots = slot_model(true);
            let (tx, rx) = channel::<CoinAcceptorCommand>();
            drop(rx);

            assert!(queue_slot_change(&slots, &tx, 6, false).is_err());
            let slot = slots.row_data(0).unwrap();
            assert!(slot.enabled);
            assert!(!slot.pending);
        }
    }
}

mod virtual_keyboard {
    use super::*;
    use slint::platform::Key;
    use slint::*;

    pub fn init(app: &MainWindow) {
        let weak = app.as_weak();
        app.global::<VirtualKeyboardHandler>().on_key_pressed({
            move |key| {
                let window = weak.unwrap();

                // Check if the right arrow was pressed - trigger autocomplete
                if key == SharedString::from(Key::RightArrow) {
                    let handler = window.global::<AutocompleteHandler>();
                    let current = handler.get_trigger_autocomplete_toggle();
                    handler.set_trigger_autocomplete_toggle(!current);
                }

                window
                    .window()
                    .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: key.clone() });
                window
                    .window()
                    .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: key });
            }
        });
    }
}

mod autocomplete_handler {
    use super::*;

    pub fn init(app: &MainWindow) {
        app.global::<AutocompleteHandler>()
            .on_find_suggestion(|input, suggestions| {
                if input.is_empty() {
                    return slint::SharedString::default();
                }

                let input_lower = input.to_lowercase();

                // Find the first suggestion that starts with the input (case-insensitive)
                for suggestion in suggestions.iter() {
                    let suggestion_lower = suggestion.to_lowercase();
                    if suggestion_lower.starts_with(&input_lower) && suggestion_lower != input_lower
                    {
                        return suggestion;
                    }
                }

                slint::SharedString::default()
            });

        app.global::<AutocompleteHandler>()
            .on_get_suggestion_suffix(|typed, suggestion| {
                if suggestion.is_empty() {
                    return slint::SharedString::default();
                }

                // Get the suffix after the typed text (if nothing's typed
                // yet — e.g. a tap-triggered suggestion — this is the whole
                // suggestion)
                let typed_len = typed.chars().count();
                let suffix: String = suggestion.chars().skip(typed_len).collect();
                slint::SharedString::from(suffix)
            });

        app.global::<AutocompleteHandler>()
            .on_is_valid_input(|input, suggestions| {
                if input.is_empty() {
                    return false;
                }

                let input_lower = input.to_lowercase();

                // Check if input exactly matches any suggestion (case-insensitive)
                suggestions.iter().any(|s| s.to_lowercase() == input_lower)
            });
    }
}

mod fund_fetcher {
    use super::*;
    use crate::funds;
    use slint::*;

    pub fn init(app: &MainWindow, config: &Config) {
        let app_handle = app.clone_strong();

        let Some(ref token) = config.token else {
            warn!("⚠️  No token loaded, donation functions unavailable");
            app_handle
                .set_available_funds(slint::ModelRc::new(slint::VecModel::<FundItem>::default()));
            app_handle
                .set_available_fund_ids(slint::ModelRc::new(slint::VecModel::<i32>::default()));

            return;
        };

        let token = token.clone();
        let token_usernames = token.clone();
        app.on_fetch_funds(move || {
            info!("🔍 Fetching detailed funds from API...");
            let app = app_handle.clone_strong();
            let token = token.clone();

            slint::spawn_local(async move {
                match funds::fetch_detailed_funds(&token).await {
                    Ok(mut value) => {
                        info!("✅ Fetched {} detailed funds", value.len());

                        // Sort so that funds containing "Аренда" come first
                        value.sort_by(|a, b| {
                            let a_has = a.name.contains("Аренда");
                            let b_has = b.name.contains("Аренда");
                            match (a_has, b_has) {
                                (true, false) => std::cmp::Ordering::Less,
                                (false, true) => std::cmp::Ordering::Greater,
                                _ => a.id.cmp(&b.id),
                            }
                        });

                        // Convert funds to FundItem models with rendered donut charts
                        let model_data: Vec<FundItem> = value
                            .iter()
                            .map(|fund| {
                                let percent = if fund.target_value > 0.0 {
                                    ((fund.collected_value / fund.target_value) * 100.0).round()
                                        as i32
                                } else {
                                    0
                                };

                                let summary_text = std::format!(
                                    "{} / {} {}",
                                    funds::format_amount(fund.collected_value),
                                    funds::format_amount(fund.target_value),
                                    fund.target_currency
                                );

                                let donut = funds::render_donut_chart(
                                    fund.target_value,
                                    fund.collected_value,
                                    &fund.donations,
                                    240,
                                    240,
                                );

                                FundItem {
                                    id: fund.id,
                                    name: slint::SharedString::from(fund.name.clone()),
                                    target_value: fund.target_value.round() as i32,
                                    collected_value: fund.collected_value.round() as i32,
                                    target_currency: slint::SharedString::from(
                                        fund.target_currency.clone(),
                                    ),
                                    percent,
                                    summary_text: slint::SharedString::from(summary_text),
                                    donut,
                                }
                            })
                            .collect();

                        // Also store fund IDs separately for lookup
                        let fund_ids: Vec<i32> = value.iter().map(|f| f.id).collect();

                        // Set the properties on MainWindow
                        app.set_available_funds(slint::ModelRc::new(slint::VecModel::from(
                            model_data,
                        )));
                        app.set_available_fund_ids(slint::ModelRc::new(slint::VecModel::from(
                            fund_ids,
                        )));
                    }
                    Err(e) => {
                        error!("❌ Failed to fetch funds: {}", e);
                        app.set_available_funds(slint::ModelRc::new(
                            slint::VecModel::<FundItem>::default(),
                        ));
                        app.set_available_fund_ids(slint::ModelRc::new(
                            slint::VecModel::<i32>::default(),
                        ));
                    }
                }
            })
            .unwrap();
        });

        let app_handle = app.clone_strong();
        app.on_fetch_usernames(move || {
            info!("🔍 Fetching usernames from API...");
            let app = app_handle.clone_strong();
            let token = token_usernames.clone();

            slint::spawn_local(async move {
                match donation::fetch_usernames(&token).await {
                    Ok(value) => {
                        info!("✅ Fetched {} usernames", value.len());

                        // Convert usernames to string array for the input autocomplete
                        let model_data: Vec<slint::SharedString> = value
                            .iter()
                            .map(|username| slint::SharedString::from(username.to_string()))
                            .collect();

                        // Set the properties on MainWindow
                        app.set_usernames(slint::ModelRc::new(slint::VecModel::from(model_data)));
                    }
                    Err(e) => {
                        error!("❌ Failed to fetch usernames: {}", e);
                        app.set_usernames(slint::ModelRc::new(slint::VecModel::<
                            slint::SharedString,
                        >::default(
                        )));
                    }
                }
            })
            .unwrap();
        });
    }
}

mod donation_handler {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{RecvTimeoutError, channel};

    const INACTIVITY_TIMEOUT: Duration = Duration::from_mins(2); // 2 minutes
    const CAT_PRINT_TIMEOUT: Duration = Duration::from_secs(30);

    fn finish_cat_print(
        weak: slint::Weak<MainWindow>,
        generation: Arc<AtomicU64>,
        operation_id: u64,
        result: Result<(), String>,
    ) {
        if generation
            .compare_exchange(
                operation_id,
                operation_id.wrapping_add(1),
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            return;
        }

        match result {
            Ok(()) => info!("🐱 Cat receipt finished printing"),
            Err(error) => warn!("🐱 Cat print ended before confirmation: {}", error),
        }
        if let Some(window) = weak.upgrade() {
            window.invoke_cat_print_finished();
        }
    }

    /// Spawns a single-shot inactivity timer. Returns the Timer (must be kept alive).
    fn spawn_inactivity_timer(
        weak: slint::Weak<MainWindow>,
        cashcode_tx: Sender<bill_acceptor::CashCodeCommand>,
        printer_tx: Sender<printer::PrinterCommand>,
        token: Option<String>,
    ) -> slint::Timer {
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::SingleShot,
            INACTIVITY_TIMEOUT,
            move || {
                if let Some(window) = weak.upgrade() {
                    // Guard: only act if we're still on the InsertMoney page
                    if !window.get_on_insert_money_page() {
                        info!(
                            "⏱️  Inactivity timeout fired but not on InsertMoney page — ignoring"
                        );
                        return;
                    }
                    let amount = window.get_session_amount();
                    if amount == 0 {
                        // No money inserted — auto-cancel
                        info!("⏱️  Inactivity timeout: auto-cancelling (no money inserted)");
                        if cashcode_tx
                            .send(bill_acceptor::CashCodeCommand::Disable)
                            .is_err()
                        {
                            error!("Failed to send disable command on inactivity cancel");
                        }
                        window.set_session_amount(0);
                        window.set_session_username(slint::SharedString::default());
                        window.invoke_cancel_insert_money();
                    } else {
                        // Money inserted — auto-approve
                        info!("⏱️  Inactivity timeout: auto-approving {} AMD", amount);
                        if cashcode_tx
                            .send(bill_acceptor::CashCodeCommand::Disable)
                            .is_err()
                        {
                            error!("Failed to send disable command on inactivity approve");
                        }
                        if let Some(ref tok) = token {
                            let username = window.get_session_username().to_string();
                            let fund_id = window.get_session_fund_id();
                            let fund_name = window.get_session_fund_name().to_string();
                            let tok = tok.clone();
                            let printer_tx = printer_tx.clone();
                            slint::spawn_local(async move {
                                match donation::send_donation(&tok, fund_id, &username, amount)
                                    .await
                                {
                                    Ok(_) => {
                                        sound::play_yippee();
                                        info!("✅ Auto-approved donation sent successfully!");

                                        let receipt_data =
                                            receipt_render::ReceiptData::new_donation(
                                                username, fund_name, fund_id, amount,
                                            );
                                        let _ = printer_tx
                                            .send(printer::PrinterCommand::Receipt(receipt_data));
                                    }
                                    Err(e) => {
                                        error!("❌ Auto-approve: failed to send donation: {}", e)
                                    }
                                }
                            })
                            .unwrap();
                        } else {
                            warn!("⚠️  No token — auto-approved donation not sent to server");
                        }
                        window.set_session_amount(0);
                        window.set_session_username(slint::SharedString::default());
                        window.set_session_fund_id(0);
                        window.invoke_show_confetti_after_auto_approve();
                    }
                }
            },
        );
        timer
    }

    pub fn init(
        app: &MainWindow,
        config: &Config,
        cashcode_tx: Sender<bill_acceptor::CashCodeCommand>,
        cctalk_tx: Sender<cctalk::CoinAcceptorCommand>,
        printer_tx: Sender<printer::PrinterCommand>,
    ) {
        // Shared timer slots — replaced on each entry to InsertMoney page or bill insertion
        // Using Rc<RefCell<>> because all callbacks run on the single Slint event-loop thread.
        let inactivity_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        let countdown_ticker: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        let cat_print_generation = Arc::new(AtomicU64::new(0));

        let app_weak = app.as_weak();
        app.on_done_clicked({
            let cashcode_tx = cashcode_tx.clone();
            let cctalk_tx = cctalk_tx.clone();
            let printer_tx = printer_tx.clone();
            let token = config.token.clone();
            let app_weak = app_weak.clone();
            move |username, fund_id, amount, print_receipt| {
                let fund_name_str = app_weak
                    .upgrade()
                    .map(|w| w.get_session_fund_name().to_string())
                    .unwrap_or_default();

                info!(
                    "💰 Processing donation: {} AMD from {} to fund {} (print_receipt: {})",
                    amount, username, fund_id, print_receipt
                );

                // Stop accepting money immediately
                if cashcode_tx
                    .send(bill_acceptor::CashCodeCommand::Disable)
                    .is_err()
                {
                    error!("Failed to send disable command to CashCode on done click");
                }
                if cctalk_tx
                    .send(cctalk::CoinAcceptorCommand::Disable)
                    .is_err()
                {
                    error!("Failed to send disable command to ccTalk coin acceptor on done click");
                }
                if let Some(window) = app_weak.upgrade()
                    && window.get_session_is_box()
                {
                    let mut state = BoxState::load(Path::new(DEFAULT_BOX_STATE_PATH));
                    state.amount += amount;
                    state.save(Path::new(DEFAULT_BOX_STATE_PATH));
                    window.set_diag_box_amount(state.amount);
                    window.set_session_is_box(false);
                    sound::play_yippee();
                    info!(
                        "📦 Box pledge recorded: +{} AMD (total: {} AMD)",
                        amount, state.amount
                    );
                    return;
                }
                if let Some(ref token) = token {
                    // Send donation asynchronously using slint::spawn_local
                    let token = token.clone();
                    let username_str = username.to_string();
                    let printer_tx = printer_tx.clone();
                    slint::spawn_local(async move {
                        match donation::send_donation(&token, fund_id, &username_str, amount).await
                        {
                            Ok(_) => {
                                sound::play_yippee();
                                info!("✅ Donation sent successfully!");

                                if print_receipt {
                                    let receipt_data = receipt_render::ReceiptData::new_donation(
                                        username_str,
                                        fund_name_str,
                                        fund_id,
                                        amount,
                                    );
                                    let _ = printer_tx
                                        .send(printer::PrinterCommand::Receipt(receipt_data));
                                }
                            }
                            Err(e) => error!("❌ Failed to send donation: {}", e),
                        }
                    })
                    .unwrap();
                } else {
                    warn!("⚠️  No token loaded, donation not sent to server");
                }
            }
        });

        app.on_print_cat_clicked({
            let cashcode_tx = cashcode_tx.clone();
            let cctalk_tx = cctalk_tx.clone();
            let printer_tx = printer_tx.clone();
            let app_weak = app_weak.clone();
            let cat_print_generation = cat_print_generation.clone();
            move |amount| {
                info!("🐱 Print-a-cat clicked! Amount inserted: {} AMD", amount);
                let deadline = Instant::now() + CAT_PRINT_TIMEOUT;
                let operation_id = cat_print_generation
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);

                if cashcode_tx
                    .send(bill_acceptor::CashCodeCommand::Disable)
                    .is_err()
                {
                    error!("Failed to send disable command to CashCode on cat print click");
                }
                if cctalk_tx
                    .send(cctalk::CoinAcceptorCommand::Disable)
                    .is_err()
                {
                    error!(
                        "Failed to send disable command to ccTalk coin acceptor on cat print click"
                    );
                }

                let timeout_weak = app_weak.clone();
                let timeout_generation = cat_print_generation.clone();
                slint::Timer::single_shot(CAT_PRINT_TIMEOUT, move || {
                    finish_cat_print(
                        timeout_weak,
                        timeout_generation,
                        operation_id,
                        Err("30-second timeout reached".to_string()),
                    );
                });

                let printer_tx = printer_tx.clone();
                let completion_weak = app_weak.clone();
                let completion_generation = cat_print_generation.clone();
                slint::spawn_local(async move {
                    let cat_img = match cat_fetch::fetch_cat_image().await {
                        Ok(img) => Some(img),
                        Err(e) => {
                            error!("❌ Failed to fetch cat image: {}", e);
                            None
                        }
                    };

                    // The timeout may have fired while the image request was in
                    // flight. Do not enqueue a stale cat after returning home.
                    if completion_generation.load(Ordering::SeqCst) != operation_id {
                        info!(
                            "🐱 Cat image arrived after the print request expired; discarding it"
                        );
                        return;
                    }

                    let receipt_data = receipt_render::ReceiptData::new_cat(amount, cat_img);
                    let (reply_tx, reply_rx) = channel();
                    if printer_tx
                        .send(printer::PrinterCommand::ReceiptWithCompletion {
                            data: receipt_data,
                            deadline,
                            reply: reply_tx,
                        })
                        .is_err()
                    {
                        finish_cat_print(
                            completion_weak,
                            completion_generation,
                            operation_id,
                            Err("printer worker unavailable".to_string()),
                        );
                        return;
                    }

                    thread::spawn(move || {
                        let wait = deadline.saturating_duration_since(Instant::now());
                        let result = match reply_rx.recv_timeout(wait) {
                            Ok(result) => result,
                            Err(RecvTimeoutError::Timeout) => {
                                Err("30-second timeout reached".to_string())
                            }
                            Err(RecvTimeoutError::Disconnected) => {
                                Err("printer worker stopped before replying".to_string())
                            }
                        };
                        if let Err(error) = slint::invoke_from_event_loop(move || {
                            finish_cat_print(
                                completion_weak,
                                completion_generation,
                                operation_id,
                                result,
                            );
                        }) {
                            error!("Failed to report cat print completion to the UI: {}", error);
                        }
                    });
                })
                .unwrap();
            }
        });

        // enter-insert-money: start 3-minute inactivity timer + countdown ticker
        let weak_enter = app.as_weak();
        let cashcode_tx_enter = cashcode_tx.clone();
        let printer_tx_enter = printer_tx.clone();
        let token_enter = config.token.clone();
        let timer_enter = inactivity_timer.clone();
        let ticker_enter = countdown_ticker.clone();
        app.on_enter_insert_money(move || {
            info!(
                "⏱️  InsertMoney entered — starting {:?} inactivity timer",
                INACTIVITY_TIMEOUT
            );
            // Reset the countdown display
            if let Some(w) = weak_enter.upgrade() {
                w.set_inactivity_seconds_left(INACTIVITY_TIMEOUT.as_secs() as _);
            }
            // Main timeout timer
            let timer = spawn_inactivity_timer(
                weak_enter.clone(),
                cashcode_tx_enter.clone(),
                printer_tx_enter.clone(),
                token_enter.clone(),
            );
            *timer_enter.borrow_mut() = Some(timer);
            // Countdown ticker (1-second decrement)
            let weak_tick = weak_enter.clone();
            let ticker = slint::Timer::default();
            ticker.start(
                slint::TimerMode::Repeated,
                Duration::from_secs(1),
                move || {
                    if let Some(w) = weak_tick.upgrade() {
                        let current = w.get_inactivity_seconds_left();
                        if current > 0 {
                            w.set_inactivity_seconds_left(current - 1);
                        }
                    }
                },
            );
            *ticker_enter.borrow_mut() = Some(ticker);
        });

        // activity-on-insert-money: reset both timers when a bill is inserted
        let weak_activity = app.as_weak();
        let cashcode_tx_activity = cashcode_tx.clone();
        let printer_tx_activity = printer_tx.clone();
        let token_activity = config.token.clone();
        let timer_activity = inactivity_timer.clone();
        let ticker_activity = countdown_ticker.clone();
        app.on_activity_on_insert_money(move || {
            if !weak_activity
                .upgrade()
                .is_some_and(|w| w.get_on_insert_money_page())
            {
                return;
            }
            info!("⏱️  Bill inserted — resetting inactivity timer");
            // Reset countdown display
            if let Some(w) = weak_activity.upgrade() {
                w.set_inactivity_seconds_left(INACTIVITY_TIMEOUT.as_secs() as _);
            }
            // Replace main timeout timer
            let timer = spawn_inactivity_timer(
                weak_activity.clone(),
                cashcode_tx_activity.clone(),
                printer_tx_activity.clone(),
                token_activity.clone(),
            );
            *timer_activity.borrow_mut() = Some(timer);
            // Replace countdown ticker
            let weak_tick = weak_activity.clone();
            let ticker = slint::Timer::default();
            ticker.start(
                slint::TimerMode::Repeated,
                Duration::from_secs(1),
                move || {
                    if let Some(w) = weak_tick.upgrade() {
                        let current = w.get_inactivity_seconds_left();
                        if current > 0 {
                            w.set_inactivity_seconds_left(current - 1);
                        }
                    }
                },
            );
            *ticker_activity.borrow_mut() = Some(ticker);
        });

        // leave-insert-money: stop both timers when user exits normally (cancel or done)
        let timer_leave = inactivity_timer.clone();
        let ticker_leave = countdown_ticker.clone();
        app.on_leave_insert_money(move || {
            info!("⏱️  InsertMoney left — stopping inactivity timers");
            *timer_leave.borrow_mut() = None; // drops Timer → cancels it
            *ticker_leave.borrow_mut() = None; // drops Timer → cancels it
        });

        // Drive confetti animation from Rust with a two-step approach:
        // 1. show-confetti is already set to true by the Slint side (overlay is created)
        // 2. After a brief delay, set confetti-falling = true (triggers the animations)
        // 3. After animation completes, reset both properties
        let weak = app.as_weak();
        app.on_confetti_started(move || {
            crate::sound::play_yippee();
            // Step 1: trigger falling after a short delay so the component is fully rendered
            let weak_fall = weak.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
                if let Some(window) = weak_fall.upgrade() {
                    window.set_confetti_falling(true);
                }
            });

            // Step 2: dismiss everything after animations complete
            let weak_dismiss = weak.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(2500), move || {
                if let Some(window) = weak_dismiss.upgrade() {
                    window.set_confetti_falling(false);
                    window.set_show_confetti(false);
                }
            });
        });

        // Warmup: run the animation once at startup (no sound) so all SVGs are
        // rasterized and cached before the first real donation triggers it.
        let weak_warmup = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(500), move || {
            if let Some(window) = weak_warmup.upgrade() {
                info!("🎉 Warming up confetti cache...");
                window.set_show_confetti(true);
                window.set_confetti_falling(true);

                let weak_done = weak_warmup.clone();
                slint::Timer::single_shot(std::time::Duration::from_millis(1000), move || {
                    if let Some(window) = weak_done.upgrade() {
                        window.set_confetti_falling(false);
                        window.set_show_confetti(false);
                    }
                });
            }
        });
    }
}

mod diagnostics_handler {
    use super::*;
    use slint::{ModelRc, Timer, TimerMode, VecModel};
    use std::cell::Cell;
    use std::sync::mpsc::channel;

    const MAX_LOG_LINES: usize = 300;

    fn printer_status_entry(status: printer::PrinterStatus) -> LogEntry {
        let mut problems = Vec::new();
        if !status.online {
            problems.push("offline");
        }
        if status.cover_open {
            problems.push("cover open");
        }
        if status.paper_out {
            problems.push("out of paper");
        }
        if status.cutter_error {
            problems.push("cutter error");
        }
        if status.unrecoverable_error {
            problems.push("unrecoverable error");
        }
        if status.recoverable_error {
            problems.push("recoverable error");
        }
        if status.auto_recoverable_error {
            problems.push("temporary error");
        }

        if !problems.is_empty() {
            return LogEntry {
                level: 3,
                text: problems.join(" · ").into(),
            };
        }

        if status.paper_near_end {
            LogEntry {
                level: 2,
                text: "Online · paper low".into(),
            }
        } else {
            LogEntry {
                level: 1,
                text: "Online · cover closed · paper ready".into(),
            }
        }
    }

    /// Returns (level, text): level 0=neutral 1=ok 2=warn 3=error
    async fn check_backend(token: Option<String>) -> (i32, String) {
        use http::Request;

        let Some(tok) = token else {
            return (2, "No token configured".to_string());
        };

        let request = match Request::get("https://gateway.hackem.cc/api/funds?status=open")
            .header("Authorization", format!("Bearer {}", tok))
            .body(())
        {
            Ok(r) => r,
            Err(e) => return (3, format!("Request error: {}", e)),
        };

        match isahc::send_async(request).await {
            Ok(r) => {
                let s = r.status();
                if s.is_success() {
                    (1, format!("OK (HTTP {})", s.as_u16()))
                } else if s.as_u16() == 401 {
                    (2, "HTTP 401 — token invalid or expired".to_string())
                } else {
                    (
                        2,
                        format!(
                            "HTTP {} — {}",
                            s.as_u16(),
                            s.canonical_reason().unwrap_or("Unknown")
                        ),
                    )
                }
            }
            Err(e) => (3, format!("Unreachable: {}", e)),
        }
    }

    pub fn init(
        app: &MainWindow,
        log_rx: std::sync::mpsc::Receiver<diag_logger::LogLine>,
        cashcode_tx: Sender<bill_acceptor::CashCodeCommand>,
        cctalk_tx: Sender<cctalk::CoinAcceptorCommand>,
        printer_tx: Sender<printer::PrinterCommand>,
        token: Option<String>,
        health: Health,
    ) {
        // Build the model and hand it to the window.
        let log_model = std::rc::Rc::new(VecModel::<LogEntry>::default());
        app.set_diag_logs(ModelRc::from(log_model.clone()));

        // Drain the log channel into the model on every tick.
        let timer = Timer::default();
        timer.start(
            TimerMode::Repeated,
            std::time::Duration::from_millis(500),
            move || {
                while let Ok((lvl, text)) = log_rx.try_recv() {
                    log_model.insert(
                        0,
                        LogEntry {
                            level: lvl as i32,
                            text: text.into(),
                        },
                    );
                    if log_model.row_count() > MAX_LOG_LINES {
                        log_model.remove(log_model.row_count() - 1);
                    }
                }
            },
        );
        std::mem::forget(timer);

        let cashcode_tx_reset = cashcode_tx;
        app.on_diag_reset_bills(move || {
            info!("🔄 Diagnostics: resetting bill acceptor");
            if cashcode_tx_reset
                .send(bill_acceptor::CashCodeCommand::Reset)
                .is_err()
            {
                error!("Failed to send Reset to bill acceptor");
            }
        });

        let cctalk_tx_reenumerate = cctalk_tx;
        app.on_diag_reenumerate_coins(move || {
            info!("ccTalk: re-enumeration requested from diagnostics");
            if cctalk_tx_reenumerate
                .send(cctalk::CoinAcceptorCommand::Reenumerate)
                .is_err()
            {
                error!("Failed to send Reenumerate to coin acceptor");
            }
        });

        app.on_diag_play_sound(|| {
            info!("🔊 Diagnostics: playing sound");
            crate::sound::play_yippee();
        });

        let weak_backend = app.as_weak();
        app.on_diag_check_backend(move || {
            let weak = weak_backend.clone();
            let tok = token.clone();
            if let Some(w) = weak.upgrade() {
                w.set_diag_backend_status(LogEntry {
                    level: 0,
                    text: "Checking...".into(),
                });
            }
            slint::spawn_local(async move {
                let (level, text) = check_backend(tok).await;
                if let Some(w) = weak.upgrade() {
                    w.set_diag_backend_status(LogEntry {
                        level,
                        text: text.into(),
                    });
                }
            })
            .unwrap();
        });

        let (printer_status_tx, printer_status_rx) = channel();
        let printer_status_pending = Rc::new(Cell::new(false));
        let pending_request = printer_status_pending.clone();
        let weak_printer_request = app.as_weak();
        let printer_tx_status = printer_tx.clone();
        app.on_diag_check_printer(move || {
            if pending_request.replace(true) {
                return;
            }

            if printer_tx_status
                .send(printer::PrinterCommand::Status(printer_status_tx.clone()))
                .is_err()
            {
                pending_request.set(false);
                if let Some(window) = weak_printer_request.upgrade() {
                    window.set_diag_printer_status(LogEntry {
                        level: 3,
                        text: "Printer worker unavailable".into(),
                    });
                }
            }
        });

        let weak_printer_status = app.as_weak();
        let pending_response = printer_status_pending;
        let printer_status_timer = Timer::default();
        printer_status_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            while let Ok(result) = printer_status_rx.try_recv() {
                pending_response.set(false);
                if let Some(window) = weak_printer_status.upgrade() {
                    let entry = match result {
                        Ok(status) => printer_status_entry(status),
                        Err(error) => LogEntry {
                            level: 3,
                            text: format!("Unavailable: {error}").into(),
                        },
                    };
                    window.set_diag_printer_status(entry);
                }
            }
        });
        std::mem::forget(printer_status_timer);

        let printer_tx_test = printer_tx;
        app.on_diag_test_printer(move || {
            info!("🖨️ Diagnostics: testing receipt printer");
            if printer_tx_test
                .send(printer::PrinterCommand::TestReceipt)
                .is_err()
            {
                error!("Failed to send PrintTestReceipt command");
            }
        });

        app.on_diag_toggle_maintenance_mode(move |enabled| {
            info!(
                "🛠️ Diagnostics: maintenance mode {}",
                if enabled { "enabled" } else { "disabled" }
            );
            health.set_maintenance_mode(enabled);
            health::save_maintenance_mode(
                Path::new(health::DEFAULT_MAINTENANCE_STATE_PATH),
                enabled,
            );
        });

        app.on_diag_toggle_feature_space(move |enabled| {
            info!(
                "🛠️ Diagnostics: feature 'Space controls' {}",
                if enabled { "enabled" } else { "disabled" }
            );
            let mut flags = FeatureFlags::load(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
            flags.space = enabled;
            flags.save(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
        });

        app.on_diag_toggle_feature_games(move |enabled| {
            info!(
                "🛠️ Diagnostics: feature 'Play games' {}",
                if enabled { "enabled" } else { "disabled" }
            );
            let mut flags = FeatureFlags::load(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
            flags.games = enabled;
            flags.save(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
        });

        app.on_diag_toggle_feature_cat(move |enabled| {
            info!(
                "🛠️ Diagnostics: feature 'Print-a-cat' {}",
                if enabled { "enabled" } else { "disabled" }
            );
            let mut flags = FeatureFlags::load(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
            flags.cat = enabled;
            flags.save(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
        });

        app.on_diag_toggle_feature_member(move |enabled| {
            info!(
                "🛠️ Diagnostics: feature 'Member controls' {}",
                if enabled { "enabled" } else { "disabled" }
            );
            let mut flags = FeatureFlags::load(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
            flags.member = enabled;
            flags.save(Path::new(DEFAULT_FEATURE_FLAGS_PATH));
        });

        app.on_diag_box_username_changed(move |username| {
            let mut state = BoxState::load(Path::new(DEFAULT_BOX_STATE_PATH));
            state.username = username.to_string();
            state.save(Path::new(DEFAULT_BOX_STATE_PATH));
        });
    }
}

mod box_payout {
    use super::*;
    use chrono::Datelike;

    pub fn init(app: &MainWindow, config: &Config) {
        let token = config.token.clone();
        let weak = app.as_weak();
        let check_and_payout = move || {
            let Some(tok) = token.clone() else {
                return;
            };
            let now = chrono::Local::now();
            let tomorrow = now + chrono::Duration::days(1);
            if tomorrow.month() == now.month() {
                return;
            }
            let month_key = format!("{:04}-{:02}", now.year(), now.month());
            let state = BoxState::load(Path::new(DEFAULT_BOX_STATE_PATH));
            if state.amount <= 0
                || state.username.trim().is_empty()
                || state.last_payout_month.as_deref() == Some(month_key.as_str())
            {
                return;
            }
            let amount = state.amount;
            let username = state.username.clone();
            let weak_cb = weak.clone();
            let _ = slint::spawn_local(async move {
                match funds::fetch_open_funds(&tok).await {
                    Ok(funds_list) => {
                        if let Some(fund) =
                            funds_list.into_iter().find(|f| f.name.contains("Аренда"))
                        {
                            match donation::send_donation(&tok, fund.id, &username, amount).await {
                                Ok(_) => {
                                    info!(
                                        "📦 Monthly box payout sent: {} AMD from @{} to {}",
                                        amount, username, fund.name
                                    );
                                    let mut updated =
                                        BoxState::load(Path::new(DEFAULT_BOX_STATE_PATH));
                                    updated.amount = 0;
                                    updated.last_payout_month = Some(month_key);
                                    updated.save(Path::new(DEFAULT_BOX_STATE_PATH));
                                    if let Some(window) = weak_cb.upgrade() {
                                        window.set_diag_box_amount(0);
                                    }
                                }
                                Err(e) => error!("📦 Monthly box payout failed: {}", e),
                            }
                        } else {
                            warn!("📦 Monthly box payout: no open fund matching 'Аренда*' found");
                        }
                    }
                    Err(e) => error!("📦 Monthly box payout: failed to fetch funds: {}", e),
                }
            });
        };

        check_and_payout();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(3600),
            check_and_payout,
        );
        std::mem::forget(timer);
    }
}

mod health_handler {
    use super::*;
    use crate::home_assistant;

    /// Every startup (so every deploy or reboot) briefly reports both
    /// acceptors as "Initializing" before their first successful poll —
    /// that's not a real fault. Only push an error to Home Assistant if it's
    /// still unhealthy after this long; the local kiosk screen still reacts
    /// instantly regardless, since that check is separate from this one.
    const HA_ERROR_GRACE_PERIOD: Duration = Duration::from_secs(15);

    pub fn init(app: &MainWindow, health: Health, config: &Config, skip_acceptors: bool) {
        if skip_acceptors {
            app.invoke_acceptor_health_changed(true);
            return;
        }

        // Drivers report independently of the UI so the Home Assistant sensor and
        // watchdog still detect failed or stalled workers.
        health.start_watchdog();
        let weak = app.as_weak();

        let ha_target = config
            .home_assistant_token
            .clone()
            .map(|token| (config.home_assistant_api_url.clone(), token));
        if ha_target.is_none() {
            warn!("⚠️  No Home Assistant token configured, health sensor push disabled");
        }

        let timer = slint::Timer::default();
        let mut last_available = None;
        let mut last_reboot_streak = health.reboot_streak();
        let mut last_pushed_available: Option<bool> = None;
        let mut unhealthy_since: Option<Instant> = None;
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(100),
            move || {
                let snapshot = health.snapshot();
                let available = snapshot.healthy();
                if last_available != Some(available) {
                    if let Some(window) = weak.upgrade() {
                        window.invoke_acceptor_health_changed(available);
                    }
                    last_available = Some(available);
                }

                // Home Assistant push: debounced separately from the local UI
                // above, so a normal few-second startup blip never alerts.
                let should_push = if available {
                    unhealthy_since = None;
                    last_pushed_available != Some(true)
                } else {
                    let since = *unhealthy_since.get_or_insert_with(Instant::now);
                    since.elapsed() >= HA_ERROR_GRACE_PERIOD && last_pushed_available != Some(false)
                };
                if should_push {
                    last_pushed_available = Some(available);
                    if let Some((api_url, token)) = ha_target.clone() {
                        let _ = slint::spawn_local(async move {
                            if let Err(e) =
                                home_assistant::push_health(&api_url, &token, &snapshot).await
                            {
                                error!("Failed to push health sensor to Home Assistant: {}", e);
                            }
                        });
                    }
                }

                // Persist so a future reboot (or crash) knows how many
                // consecutive attempts have already failed to fix this.
                let reboot_streak = health.reboot_streak();
                if reboot_streak != last_reboot_streak {
                    health::save_reboot_streak(
                        Path::new(health::DEFAULT_REBOOT_STATE_PATH),
                        reboot_streak,
                    );
                    last_reboot_streak = reboot_streak;
                }
            },
        );
        std::mem::forget(timer);
    }
}

mod home_assistant_handler {
    use super::*;
    use crate::home_assistant::ChromiumManager;
    use std::sync::Arc;

    pub fn init(app: &MainWindow, config: &Config) {
        let chromium = Arc::new(ChromiumManager::new());
        info!(
            "Home Assistant URL configured: {}",
            config.home_assistant_url
        );

        // Launch Chromium when showing Home Assistant page
        let chromium_show = chromium.clone();
        let url_for_launch = config.home_assistant_url.clone();
        app.on_show_home_assistant(move || {
            info!("Showing Home Assistant page, launching Chromium");
            if let Err(e) = chromium_show.launch(&url_for_launch) {
                error!("Failed to launch Chromium: {}", e);
            }
        });

        // Close Chromium when hiding Home Assistant page
        let chromium_hide = chromium.clone();
        app.on_hide_home_assistant(move || {
            info!("Hiding Home Assistant page, closing Chromium");
            chromium_hide.close();
        });

        // HTTP listener so HASS can POST /close-hass to dismiss its own page
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let port = config.hass_api_port;
        thread::spawn(move || {
            home_assistant::start_close_listener(port, tx);
        });

        let weak = app.as_weak();
        thread::spawn(move || {
            while rx.recv().is_ok() {
                let weak = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak.upgrade() {
                        window.invoke_close_hass_remote();
                    }
                });
            }
        });
    }
}

mod game_handler {
    use super::*;
    use crate::config::GameEntry;
    use crate::retroarch::RetroArchManager;
    use slint::{Timer, TimerMode};
    use std::sync::Arc;

    pub fn init(app: &MainWindow, config: &Config, printer_tx: Sender<printer::PrinterCommand>) {
        // Populate game-names from config (empty list → UI uses built-in fallback)
        if !config.games.is_empty() {
            let names: Vec<slint::SharedString> = config
                .games
                .iter()
                .map(|g| slint::SharedString::from(g.name.clone()))
                .collect();
            app.set_game_names(slint::ModelRc::new(slint::VecModel::from(names)));
        }

        let retroarch = Arc::new(RetroArchManager::new(&config.retroarch_command));
        let games = config.games.clone();

        // Active timers — kept alive via Rc<RefCell<>>
        let session_timer: Rc<RefCell<Option<Timer>>> = Rc::new(RefCell::new(None));
        let two_min_timer: Rc<RefCell<Option<Timer>>> = Rc::new(RefCell::new(None));
        let one_min_timer: Rc<RefCell<Option<Timer>>> = Rc::new(RefCell::new(None));
        let tick_timer: Rc<RefCell<Option<Timer>>> = Rc::new(RefCell::new(None));

        let weak = app.as_weak();

        // External fullscreen applications must not cover the issue page.
        app.on_stop_game_for_technical_issue({
            let retroarch = retroarch.clone();
            let session_timer = session_timer.clone();
            let two_min_timer = two_min_timer.clone();
            let one_min_timer = one_min_timer.clone();
            let tick_timer = tick_timer.clone();
            let weak = weak.clone();
            move || {
                retroarch.close();
                *session_timer.borrow_mut() = None;
                *two_min_timer.borrow_mut() = None;
                *one_min_timer.borrow_mut() = None;
                *tick_timer.borrow_mut() = None;
                if let Some(window) = weak.upgrade() {
                    window.set_game_seconds_left(0);
                }
            }
        });

        app.on_launch_game({
            let retroarch = retroarch.clone();
            let games = games.clone();
            let session_timer = session_timer.clone();
            let two_min_timer = two_min_timer.clone();
            let one_min_timer = one_min_timer.clone();
            let tick_timer = tick_timer.clone();
            let weak = weak.clone();
            let printer_tx = printer_tx;

            move |amount, game_name, print_receipt| {
                // Clear any existing timers first
                *session_timer.borrow_mut() = None;
                *two_min_timer.borrow_mut() = None;
                *one_min_timer.borrow_mut() = None;
                *tick_timer.borrow_mut() = None;

                // Compute session duration: 100 AMD = 300 seconds
                let total_secs = (amount as u64) * 3;
                info!(
                    "🎮 Game session: {} AMD → {} sec, game: {} (print_receipt: {})",
                    amount, total_secs, game_name, print_receipt
                );

                if print_receipt {
                    let game_name_str = game_name.to_string();
                    let duration_mins = total_secs / 60;
                    let duration_rem = total_secs % 60;
                    let duration_str = if duration_rem == 0 {
                        format!("{}m", duration_mins)
                    } else {
                        format!("{}m {}s", duration_mins, duration_rem)
                    };

                    let printer_tx = printer_tx.clone();
                    let _ = slint::spawn_local(async move {
                        let receipt_data = receipt_render::ReceiptData::new_game(
                            "guest".to_string(),
                            game_name_str,
                            duration_str,
                            amount,
                        );
                        let _ = printer_tx.send(printer::PrinterCommand::Receipt(receipt_data));
                    });
                }

                // Find the matching GameEntry (if configured), otherwise use a blank entry
                // so RetroArch launches with its own saved config.
                let entry: GameEntry = games
                    .iter()
                    .find(|g| g.name == game_name.as_str())
                    .cloned()
                    .unwrap_or_else(|| GameEntry {
                        name: game_name.to_string(),
                        core: String::new(),
                        rom: String::new(),
                    });

                if let Err(e) = retroarch.launch(&entry) {
                    error!("🎮 Failed to launch RetroArch: {}", e);
                    // No RetroArch → still start the UI session so the user isn't stuck
                }

                // Initialise countdown display
                if let Some(w) = weak.upgrade() {
                    w.set_game_seconds_left(total_secs as i32);
                }

                // ── 1-second countdown ticker ──────────────────────────────────
                // Also polls RetroArch: if it has crashed or exited early, end the
                // session immediately instead of leaving a frozen/glitched screen
                // up for the rest of the time the player paid for.
                {
                    let weak_tick = weak.clone();
                    let retroarch_tick = retroarch.clone();
                    let session_tick = session_timer.clone();
                    let two_tick = two_min_timer.clone();
                    let one_tick = one_min_timer.clone();
                    let ticker = Timer::default();
                    ticker.start(TimerMode::Repeated, Duration::from_secs(1), move || {
                        if let Some(w) = weak_tick.upgrade() {
                            let cur = w.get_game_seconds_left();
                            if cur > 0 {
                                if retroarch_tick.is_running() {
                                    w.set_game_seconds_left(cur - 1);
                                } else {
                                    info!(
                                        "🎮 RetroArch exited unexpectedly — ending game session early"
                                    );
                                    retroarch_tick.close();
                                    *session_tick.borrow_mut() = None;
                                    *two_tick.borrow_mut() = None;
                                    *one_tick.borrow_mut() = None;
                                    w.set_game_seconds_left(0);
                                    w.invoke_game_time_expired();
                                }
                            }
                        }
                    });
                    *tick_timer.borrow_mut() = Some(ticker);
                }

                // ── "2 minutes left" milestone ────────────────────────────────
                if total_secs > 120 {
                    let fire_at = Duration::from_secs(total_secs - 120);
                    let t = Timer::default();
                    t.start(TimerMode::SingleShot, fire_at, || {
                        info!("🔊 Announcing: 2 minutes left");
                        crate::sound::play_two_minutes_left();
                    });
                    *two_min_timer.borrow_mut() = Some(t);
                }

                // ── "1 minute left" milestone ─────────────────────────────────
                if total_secs > 60 {
                    let fire_at = Duration::from_secs(total_secs - 60);
                    let t = Timer::default();
                    t.start(TimerMode::SingleShot, fire_at, || {
                        info!("🔊 Announcing: 1 minute left");
                        crate::sound::play_one_minute_left();
                    });
                    *one_min_timer.borrow_mut() = Some(t);
                }

                // ── Session-end timer ─────────────────────────────────────────
                {
                    let retroarch_end = retroarch.clone();
                    let weak_end = weak.clone();
                    let tick_end = tick_timer.clone();
                    let two_end = two_min_timer.clone();
                    let one_end = one_min_timer.clone();

                    let t = Timer::default();
                    t.start(
                        TimerMode::SingleShot,
                        Duration::from_secs(total_secs),
                        move || {
                            info!("🎮 Game session expired — closing RetroArch");
                            retroarch_end.close();

                            // Stop all running timers
                            *tick_end.borrow_mut() = None;
                            *two_end.borrow_mut() = None;
                            *one_end.borrow_mut() = None;

                            if let Some(w) = weak_end.upgrade() {
                                w.set_game_seconds_left(0);
                                w.invoke_game_time_expired();
                            }
                        },
                    );
                    *session_timer.borrow_mut() = Some(t);
                }
            }
        });
    }
}
