mod app;
mod service;
mod startup;
mod ui;

use std::io::{self, stdout};
use std::time::{Duration, Instant};

use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, prelude::*};

use std::sync::Arc;

use app::App;
use service::{CommandRunner, LocalRunner, SshRunner, validate_systemctl_version};
use startup::Connection;

const LIVE_TAIL_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Opens the connection and confirms systemd is usable on the other end.
/// The error is a ready-to-show message: printed on stderr when the
/// connection came from a CLI flag, or shown in the startup menu.
fn connect(connection: Connection) -> Result<(Arc<dyn CommandRunner>, Option<String>), String> {
    let (runner, host_label): (Arc<dyn CommandRunner>, Option<String>) = match connection {
        Connection::Local => (Arc::new(LocalRunner), None),
        Connection::Ssh(ssh_args) => {
            let label = service::ssh_destination(&ssh_args).unwrap_or_else(|| ssh_args.join(" "));
            eprintln!("Connecting to {label}...");
            let runner =
                SshRunner::connect(ssh_args).map_err(|e| format!("SSH connection failed: {e}"))?;
            (Arc::new(runner), Some(label))
        }
    };

    match validate_systemctl_version(runner.as_ref()) {
        Ok(version) => {
            if host_label.is_some() {
                eprintln!("Connected. Remote systemd {version}.");
            }
            Ok((runner, host_label))
        }
        Err(e) => Err(match host_label.as_deref() {
            Some(host) => format!(
                "Error: systemctl is not available on remote host '{host}'.\n\
                 Ensure the remote host is running Linux with systemd installed.\n\
                 Detail: {e}"
            ),
            None => format!(
                "Error: systemctl is not available on this machine.\n\
                 systemdmgr requires Linux with systemd. It cannot run natively on macOS or other non-systemd systems.\n\
                 To manage services on a remote Linux host, pick SSH in the menu or run: systemdmgr --ssh <destination>\n\
                 Detail: {e}"
            ),
        }),
    }
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // No connection flag means the user is asked in the startup menu instead.
    let mut cli_connection: Option<Connection> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "version" | "--version" | "-v" => {
                println!("systemdmgr {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--local" => cli_connection = Some(Connection::Local),
            // Everything after --ssh is forwarded to the ssh client verbatim,
            // using ssh's own `[options] destination` syntax.
            "--ssh" => {
                let rest = &args[i + 1..];
                if rest.is_empty() {
                    eprintln!(
                        "--ssh requires ssh arguments (e.g., --ssh user@server or --ssh -p 2222 -i key user@server)"
                    );
                    std::process::exit(1);
                }
                cli_connection = Some(Connection::Ssh(rest.to_vec()));
                i = args.len();
            }
            arg => {
                eprintln!("Unknown argument: {arg}");
                eprintln!(
                    "Usage: systemdmgr [version] [--local | --ssh [ssh-options] destination]"
                );
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let (runner, host_label) = match cli_connection {
        Some(connection) => connect(connection).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1);
        }),
        // A failed attempt returns to the menu with the reason on screen, so a
        // mistyped host or an unreachable server can be corrected in place.
        None => {
            let mut error = None;
            loop {
                let Some(connection) = startup::choose_connection(error.take())? else {
                    return Ok(());
                };
                match connect(connection) {
                    Ok(connected) => break connected,
                    Err(e) => error = Some(e),
                }
            }
        }
    };

    // Setup terminal with mouse capture
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(runner, host_label);
    let mut last_live_tail_refresh = Instant::now();
    let mut last_live_indicator_blink = Instant::now();
    let mut live_indicator_on = true;
    let mut was_actively_tailing = false;

    loop {
        app.check_action_progress();
        app.check_log_refresh_progress();
        let live_mode = !app.log_paused && app.show_logs;
        let actively_tailing = live_mode && app.logs_at_bottom;

        if actively_tailing && !was_actively_tailing {
            live_indicator_on = true;
            last_live_tail_refresh = Instant::now();
            last_live_indicator_blink = Instant::now();
        }

        if actively_tailing {
            while last_live_indicator_blink.elapsed() >= LIVE_TAIL_REFRESH_INTERVAL {
                live_indicator_on = !live_indicator_on;
                last_live_indicator_blink += LIVE_TAIL_REFRESH_INTERVAL;
            }

            if last_live_tail_refresh.elapsed() >= LIVE_TAIL_REFRESH_INTERVAL {
                app.refresh_logs();
                while last_live_tail_refresh.elapsed() >= LIVE_TAIL_REFRESH_INTERVAL {
                    last_live_tail_refresh += LIVE_TAIL_REFRESH_INTERVAL;
                }
            }
        }
        was_actively_tailing = actively_tailing;

        terminal.draw(|frame| ui::render(frame, &mut app, live_indicator_on))?;

        let mut poll_timeout =
            if app.action_in_progress || app.refresh_in_flight() || app.log_refresh_in_flight() {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(60)
            };

        if actively_tailing {
            let refresh_wait =
                LIVE_TAIL_REFRESH_INTERVAL.saturating_sub(last_live_tail_refresh.elapsed());
            let blink_wait =
                LIVE_TAIL_REFRESH_INTERVAL.saturating_sub(last_live_indicator_blink.elapsed());
            poll_timeout = poll_timeout.min(refresh_wait.min(blink_wait));
        }

        if !event::poll(poll_timeout)? {
            continue;
        }

        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                // Help can be toggled from anywhere (except modals)
                if key.code == KeyCode::Char('?')
                    && !app.show_status_picker
                    && !app.show_type_picker
                    && !app.show_priority_picker
                    && !app.show_time_picker
                    && !app.show_file_state_picker
                    && !app.show_confirm
                {
                    app.toggle_help();
                    continue;
                }

                // Help overlay: scroll with arrows/PgUp/PgDn/g/G; close with Esc/q
                if app.show_help {
                    let viewport = app.help_viewport_lines.max(1);
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                            app.show_help = false;
                        }
                        KeyCode::Down => app.help_scroll_down(1),
                        KeyCode::Up => app.help_scroll_up(1),
                        KeyCode::PageDown | KeyCode::Char(' ') => app.help_scroll_down(viewport),
                        KeyCode::PageUp => app.help_scroll_up(viewport),
                        KeyCode::Home | KeyCode::Char('g') => app.help_scroll_to_top(),
                        KeyCode::End | KeyCode::Char('G') => app.help_scroll_to_bottom(),
                        _ => {}
                    }
                    continue;
                }

                // Status picker modal
                if app.show_status_picker {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('s') => app.close_status_picker(),
                        KeyCode::Down => app.status_picker_next(),
                        KeyCode::Up => app.status_picker_previous(),
                        KeyCode::Enter => app.status_picker_confirm(),
                        _ => {}
                    }
                    continue;
                }

                // Type picker modal
                if app.show_type_picker {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('t') => app.close_type_picker(),
                        KeyCode::Down => app.type_picker_next(),
                        KeyCode::Up => app.type_picker_previous(),
                        KeyCode::Enter => app.type_picker_confirm(),
                        _ => {}
                    }
                    continue;
                }

                // Priority picker modal
                if app.show_priority_picker {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('p') => app.close_priority_picker(),
                        KeyCode::Down => app.priority_picker_next(),
                        KeyCode::Up => app.priority_picker_previous(),
                        KeyCode::Enter => app.priority_picker_confirm(),
                        _ => {}
                    }
                    continue;
                }

                // Time range picker modal
                if app.show_time_picker {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('T') => app.close_time_picker(),
                        KeyCode::Down => app.time_picker_next(),
                        KeyCode::Up => app.time_picker_previous(),
                        KeyCode::Enter => app.time_picker_confirm(),
                        _ => {}
                    }
                    continue;
                }

                // File state picker modal
                if app.show_file_state_picker {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('f') => app.close_file_state_picker(),
                        KeyCode::Down => app.file_state_picker_next(),
                        KeyCode::Up => app.file_state_picker_previous(),
                        KeyCode::Enter => app.file_state_picker_confirm(),
                        _ => {}
                    }
                    continue;
                }

                // Action picker modal
                if app.show_action_picker {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('x') => app.close_action_picker(),
                        KeyCode::Down => app.action_picker_next(),
                        KeyCode::Up => app.action_picker_previous(),
                        KeyCode::Enter => app.action_picker_confirm(),
                        KeyCode::Char(c) => {
                            if let Some(idx) =
                                app.available_actions.iter().position(|a| a.shortcut() == c)
                            {
                                app.action_picker_state.select(Some(idx));
                                app.action_picker_confirm();
                            }
                        }
                        _ => {}
                    }
                    continue;
                }

                // Confirmation dialog modal
                if app.show_confirm {
                    if app.action_in_progress {
                        // Ignore input while action is executing
                    } else if app.action_result.is_some() {
                        // Result showing — any key dismisses
                        app.dismiss_action_result();
                    } else {
                        match key.code {
                            KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_yes(),
                            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                                app.confirm_no()
                            }
                            _ => {}
                        }
                    }
                    continue;
                }

                // Details modal
                if app.show_details {
                    let visible = ui::get_details_visible_lines(&terminal.get_frame());
                    let content_height = app.detail_content_height;
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('i') | KeyCode::Enter => app.close_details(),
                        KeyCode::Down => app.detail_scroll_down(1, content_height, visible),
                        KeyCode::Up => app.detail_scroll_up(1),
                        KeyCode::Char('g') | KeyCode::Home => {
                            app.detail_scroll = 0;
                        }
                        KeyCode::Char('G') | KeyCode::End => {
                            app.detail_scroll_down(usize::MAX, content_height, visible)
                        }
                        KeyCode::PageDown => app.detail_scroll_down(10, content_height, visible),
                        KeyCode::PageUp => app.detail_scroll_up(10),
                        _ => {}
                    }
                    continue;
                }

                // Calculate visible lines for scrolling
                let visible_lines =
                    ui::get_logs_visible_lines(&terminal.get_frame(), app.show_logs);
                let visible_unit_file_lines =
                    ui::get_unit_file_visible_lines(&terminal.get_frame(), app.show_unit_file);
                let visible_services =
                    ui::get_services_visible_lines(&terminal.get_frame(), app.show_logs);

                if app.search_mode {
                    // Branch 1: Service search mode (only reachable when show_logs=false)
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter => {
                            app.search_mode = false;
                        }
                        KeyCode::Backspace => {
                            app.search_query.pop();
                            app.update_filter();
                        }
                        KeyCode::Down => {
                            app.next();
                        }
                        KeyCode::Up => {
                            app.previous();
                        }
                        KeyCode::PageUp => {
                            app.page_up(visible_services);
                        }
                        KeyCode::PageDown => {
                            app.page_down(visible_services);
                        }
                        KeyCode::Char(c) => {
                            app.search_query.push(c);
                            app.update_filter();
                        }
                        _ => {}
                    }
                } else if app.unit_file_search_mode {
                    // Branch 2a: Unit file search typing mode
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter => {
                            app.unit_file_search_mode = false;
                        }
                        KeyCode::Backspace => {
                            app.unit_file_search_query.pop();
                            app.update_unit_file_search();
                        }
                        KeyCode::PageUp => {
                            app.scroll_unit_file_up(visible_unit_file_lines);
                        }
                        KeyCode::PageDown => {
                            app.scroll_unit_file_down(visible_unit_file_lines);
                        }
                        KeyCode::Char(c) => {
                            app.unit_file_search_query.push(c);
                            app.update_unit_file_search();
                        }
                        _ => {}
                    }
                } else if app.show_unit_file {
                    // Branch 2b: Unit file normal mode
                    match key.code {
                        KeyCode::Char('v') | KeyCode::Esc | KeyCode::Char('q') => {
                            if !app.unit_file_search_query.is_empty()
                                && key.code != KeyCode::Char('v')
                            {
                                app.clear_unit_file_search();
                            } else {
                                app.close_unit_file();
                            }
                        }
                        KeyCode::Char('/') => {
                            app.unit_file_search_mode = true;
                        }
                        KeyCode::Char('n') => {
                            app.next_unit_file_match(visible_unit_file_lines);
                        }
                        KeyCode::Char('N') => {
                            app.prev_unit_file_match(visible_unit_file_lines);
                        }
                        KeyCode::Down => {
                            app.scroll_unit_file_down(1);
                        }
                        KeyCode::Up => {
                            app.scroll_unit_file_up(1);
                        }
                        KeyCode::Char('g') | KeyCode::Home => {
                            app.unit_file_go_to_top();
                        }
                        KeyCode::Char('G') | KeyCode::End => {
                            app.unit_file_go_to_bottom();
                        }
                        KeyCode::PageUp => {
                            app.scroll_unit_file_up(visible_unit_file_lines);
                        }
                        KeyCode::PageDown => {
                            app.scroll_unit_file_down(visible_unit_file_lines);
                        }
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.scroll_unit_file_up(visible_unit_file_lines / 2);
                        }
                        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.scroll_unit_file_down(visible_unit_file_lines / 2);
                        }
                        _ => {}
                    }
                } else if app.log_search_mode {
                    // Branch 2: Log search typing mode
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter => {
                            app.log_search_mode = false;
                        }
                        KeyCode::Backspace => {
                            app.log_search_query.pop();
                            app.update_log_search();
                        }
                        KeyCode::PageUp => {
                            app.scroll_logs_up(visible_lines);
                        }
                        KeyCode::PageDown => {
                            app.scroll_logs_down(visible_lines);
                        }
                        KeyCode::Char(c) => {
                            app.log_search_query.push(c);
                            app.update_log_search();
                        }
                        _ => {}
                    }
                } else if app.show_logs {
                    // Branch 3: Log focus normal mode
                    match key.code {
                        KeyCode::Char('l') => {
                            app.clear_log_search();
                            app.toggle_logs();
                        }
                        KeyCode::Esc | KeyCode::Char('q') => {
                            if !app.log_search_query.is_empty() {
                                app.clear_log_search();
                            } else if app.navigated_from_system_logs {
                                // Return to global system logs
                                app.navigated_from_system_logs = false;
                                app.system_logs_mode = true;
                                app.log_paused = false;
                                app.log_selected_entry = None;
                                app.last_selected_service = None;
                                app.logs.clear();
                                app.invalidate_log_entry_heights_cache();
                                app.clear_log_search();
                                app.log_filters_dirty = true;
                            } else {
                                app.log_paused = false;
                                app.show_logs = false;
                                app.system_logs_mode = false;
                            }
                        }
                        KeyCode::Char('/') => {
                            app.log_search_mode = true;
                        }
                        KeyCode::Char('n') => {
                            app.next_log_match(visible_lines);
                        }
                        KeyCode::Char('N') => {
                            app.prev_log_match(visible_lines);
                        }
                        KeyCode::Down => {
                            if app.log_selected_entry.is_some() {
                                app.log_select_next();
                            } else {
                                app.scroll_logs_down(1);
                            }
                        }
                        KeyCode::Up => {
                            if app.log_selected_entry.is_some() {
                                app.log_select_previous();
                            } else {
                                app.scroll_logs_up(1);
                            }
                        }
                        KeyCode::Enter => {
                            if app.log_selected_entry.is_some() && app.system_logs_mode {
                                app.navigate_to_log_unit();
                            }
                        }
                        KeyCode::Char('g') | KeyCode::Home => {
                            app.logs_go_to_top();
                        }
                        KeyCode::Char('G') | KeyCode::End => {
                            app.logs_go_to_bottom();
                        }
                        KeyCode::PageUp => {
                            app.scroll_logs_up(visible_lines);
                        }
                        KeyCode::PageDown => {
                            app.scroll_logs_down(visible_lines);
                        }
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.scroll_logs_up(visible_lines / 2);
                        }
                        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.scroll_logs_down(visible_lines / 2);
                        }
                        KeyCode::Char('p') => {
                            app.open_priority_picker();
                        }
                        KeyCode::Char('t') => {
                            app.open_time_picker();
                        }
                        KeyCode::Char('x') => {
                            app.open_action_picker();
                        }
                        KeyCode::Char('L') => {
                            app.toggle_system_logs();
                        }
                        KeyCode::Char('f') => {
                            app.toggle_log_paused(visible_lines);
                            if !app.log_paused {
                                app.refresh_logs();
                            }
                        }
                        _ => {}
                    }
                } else {
                    // Branch 4: Service normal mode
                    app.clear_status_message();
                    match key.code {
                        KeyCode::Char('q') => {
                            app.should_quit = true;
                        }
                        KeyCode::Char('l') => {
                            app.toggle_logs();
                        }
                        KeyCode::Char('L') => {
                            app.toggle_system_logs();
                        }
                        KeyCode::Esc => {
                            if !app.search_query.is_empty() {
                                app.clear_search();
                            } else {
                                app.should_quit = true;
                            }
                        }
                        KeyCode::Char('/') => {
                            app.search_mode = true;
                        }
                        KeyCode::Down => {
                            app.next();
                        }
                        KeyCode::Up => {
                            app.previous();
                        }
                        KeyCode::Char('g') | KeyCode::Home => {
                            app.go_to_top();
                        }
                        KeyCode::Char('G') | KeyCode::End => {
                            app.go_to_bottom();
                        }
                        KeyCode::Char('r') => {
                            app.load_services();
                            if app.error.is_none() {
                                let ts = app
                                    .last_refreshed
                                    .as_ref()
                                    .map(|t| {
                                        format!(" refreshed at {}", t.strftime("%b %d %H:%M:%S %Z"))
                                    })
                                    .unwrap_or_default();
                                app.status_message = Some(format!("SystemD Services{ts}"));
                            }
                        }
                        KeyCode::Char('u') => {
                            app.toggle_user_mode();
                        }
                        KeyCode::Char('s') => {
                            app.open_status_picker();
                        }
                        KeyCode::Char('t') => {
                            app.open_type_picker();
                        }
                        KeyCode::Char('p') => {
                            app.open_priority_picker();
                        }
                        KeyCode::Char('T') => {
                            app.open_time_picker();
                        }
                        KeyCode::Char('i') | KeyCode::Enter => {
                            app.open_details();
                        }
                        KeyCode::Char('f') => {
                            app.open_file_state_picker();
                        }
                        KeyCode::Char('v') => {
                            app.open_unit_file();
                        }
                        KeyCode::Char('x') => {
                            app.open_action_picker();
                        }
                        KeyCode::Char('R') => {
                            app.confirm_action = Some(service::UnitAction::DaemonReload);
                            app.confirm_unit_name = Some(String::new());
                            app.show_confirm = true;
                        }
                        KeyCode::PageUp => {
                            app.page_up(visible_services);
                        }
                        KeyCode::PageDown => {
                            app.page_down(visible_services);
                        }
                        _ => {}
                    }
                }
            }
            Event::Mouse(mouse) => {
                let size = terminal.size()?;
                let frame_rect = Rect::new(0, 0, size.width, size.height);
                handle_mouse_event(&mut app, mouse, frame_rect);
            }
            _ => {}
        }

        if app.should_quit {
            break;
        }
    }

    // Cleanup terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}

fn handle_mouse_event(app: &mut App, mouse: MouseEvent, frame_size: Rect) {
    // Don't handle mouse events when help or modal is shown
    if app.show_help
        || app.show_status_picker
        || app.show_type_picker
        || app.show_priority_picker
        || app.show_time_picker
        || app.show_details
        || app.show_file_state_picker
        || app.show_action_picker
        || app.show_confirm
        || app.show_unit_file
    {
        return;
    }

    let regions = ui::get_layout_regions(frame_size, app.show_logs);

    if app.show_logs {
        // Every arm below applies only inside the logs panel, so gate once here.
        let Some(logs_panel) = regions.logs_panel else {
            return;
        };
        if !mouse_in_rect(mouse, logs_panel) {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => app.scroll_logs_up(3),
            MouseEventKind::ScrollDown => app.scroll_logs_down(3),
            MouseEventKind::Down(MouseButton::Left) => {
                // +1 for the border top row
                let y_in_panel = mouse.row.saturating_sub(logs_panel.y + 1) as usize;
                if let Some(entry_idx) = ui::log_entry_at_y(app, y_in_panel) {
                    if app.log_selected_entry == Some(entry_idx) && app.system_logs_mode {
                        // Re-click on selected entry → navigate
                        app.navigate_to_log_unit();
                    } else {
                        // First click → pause and highlight
                        app.log_paused = true;
                        app.log_selected_entry = Some(entry_idx);
                    }
                }
            }
            _ => {}
        }
    } else {
        // Service mode: existing behavior, likewise scoped to the service list.
        if !mouse_in_rect(mouse, regions.services_list) {
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                app.clear_status_message();
                let y_in_list = mouse.row.saturating_sub(regions.services_list.y + 1);
                let clicked_index = app.list_state.offset() + y_in_list as usize;
                if clicked_index < app.filtered_indices.len() {
                    if app.list_state.selected() == Some(clicked_index) {
                        // Re-click on selected entry → open details
                        app.open_details();
                    } else {
                        app.list_state.select(Some(clicked_index));
                    }
                }
            }
            MouseEventKind::ScrollUp => app.previous(),
            MouseEventKind::ScrollDown => app.next(),
            _ => {}
        }
    }
}

fn mouse_in_rect(mouse: MouseEvent, rect: Rect) -> bool {
    mouse.column >= rect.x
        && mouse.column < rect.x + rect.width
        && mouse.row >= rect.y
        && mouse.row < rect.y + rect.height
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyModifiers, MouseButton};

    fn make_mouse(column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }

    #[test]
    fn test_mouse_in_rect_inside() {
        let rect = Rect::new(10, 10, 20, 15);
        assert!(mouse_in_rect(make_mouse(15, 15), rect));
    }

    #[test]
    fn test_mouse_in_rect_top_left_corner() {
        let rect = Rect::new(10, 10, 20, 15);
        assert!(mouse_in_rect(make_mouse(10, 10), rect));
    }

    #[test]
    fn test_mouse_in_rect_bottom_right_exclusive() {
        let rect = Rect::new(10, 10, 20, 15);
        // x=30, y=25 is outside (exclusive boundary)
        assert!(!mouse_in_rect(make_mouse(30, 25), rect));
    }

    #[test]
    fn test_mouse_in_rect_just_inside_bottom_right() {
        let rect = Rect::new(10, 10, 20, 15);
        // x=29, y=24 is the last inside position
        assert!(mouse_in_rect(make_mouse(29, 24), rect));
    }

    #[test]
    fn test_mouse_in_rect_outside_left() {
        let rect = Rect::new(10, 10, 20, 15);
        assert!(!mouse_in_rect(make_mouse(9, 15), rect));
    }

    #[test]
    fn test_mouse_in_rect_outside_above() {
        let rect = Rect::new(10, 10, 20, 15);
        assert!(!mouse_in_rect(make_mouse(15, 9), rect));
    }

    #[test]
    fn test_mouse_in_rect_zero_rect() {
        let rect = Rect::new(5, 5, 0, 0);
        assert!(!mouse_in_rect(make_mouse(5, 5), rect));
    }
}
