use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyModifiers, MouseEvent};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use sgr_agent_tui::{init_terminal, restore_terminal, setup_panic_hook};
use std::time::Duration;
use tokio::sync::mpsc;

use crate::audio::{AudioEvent, AudioPipeline, AudioSource};
use crate::modes;
use supervox_agent::types::{CallAnalysis, Config};

/// Async events from background tasks (analysis, follow-up, agent).
pub enum AppEvent {
    AnalysisReady(CallAnalysis),
    AnalysisError(String),
    FollowUpReady(String),
    FollowUpError(String),
    AgentChunk(String),
    AgentDone,
    AgentError(String),
}

/// Application mode.
#[derive(Debug, Clone)]
pub enum Mode {
    Live,
    Analysis { file: String },
    Agent,
    History { return_to: Box<Mode> },
    Sessions { return_to: Option<Box<Mode>> },
}

/// Application state.
pub struct App {
    pub mode: Mode,
    pub running: bool,
    pub status: String,
    pub config: Config,
    pub live_state: modes::live::LiveState,
    pub analysis_state: modes::analysis::AnalysisState,
    pub agent_state: modes::agent::AgentState,
    pub history_state: Option<modes::history::CallHistoryState>,
    /// The sessions browser; its mode's `return_to` is `None` when started as
    /// `supervox sessions` (Esc quits then).
    pub sessions: Option<crate::sessions::browser::Browser>,
    pub show_help: bool,
    /// Timed status message (text, when set). Clears after 5 seconds.
    pub status_error: Option<(String, std::time::Instant)>,
    pub audio: AudioPipeline,
    pub audio_event_rx: mpsc::UnboundedReceiver<AudioEvent>,
    pub audio_event_tx: mpsc::UnboundedSender<AudioEvent>,
    /// Sender for translation pipeline (source_id, text).
    pub translate_tx: Option<mpsc::UnboundedSender<(String, String)>>,
    /// Sender for summary pipeline (final transcript text).
    pub summary_tx: Option<mpsc::UnboundedSender<String>>,
    /// Channel for async app events (analysis, follow-up, agent).
    pub app_event_rx: mpsc::UnboundedReceiver<AppEvent>,
    pub app_event_tx: mpsc::UnboundedSender<AppEvent>,
    /// JSONL stream of the live call for outside agents.
    pub live_log: crate::live_log::LiveLog,
    /// Agent-written speaker names (`speakers.json`).
    pub speaker_map: crate::live_log::SpeakerMap,
    /// Stop flag for the external summary file watcher.
    pub summary_watch_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The "what are we listening to?" list shown when Live opens.
    pub source_picker: Option<crate::source_picker::SourcePicker>,
    /// Time, silence and disk limits of the recording in progress.
    pub watch: Option<crate::guard::Watch>,
}

impl App {
    /// External summary: the panel title names the session folder the agent's summary lands in.
    /// After stop: re-label the session's speakers from the saved WAV on a background thread
    /// (nice'd sidecar on the Neural Engine). `diarizer = "campp"`, no sidecar or no WAV: the
    /// live labels stay. The result is in `stream.jsonl`/`diarization.json`, not on screen.
    fn spawn_rediarize(&self, wav: Option<&str>) {
        #[cfg(feature = "parakeet")]
        {
            use supervox_agent::types::Diarizer;
            let bin = crate::rediarize::sidecar_path();
            let (Some(session), Some(wav)) = (self.live_log.session(), wav) else {
                return;
            };
            if self.config.diarizer != Diarizer::Fluid || !self.config.diarize || !bin.exists() {
                return;
            }
            let (session, wav, agent) = (
                session.to_path_buf(),
                std::path::PathBuf::from(wav),
                self.config.agent_name.clone(),
            );
            std::thread::spawn(
                move || match crate::rediarize::run(&session, &wav, &bin, &agent) {
                    Ok((st, n)) => tracing::info!(
                        "rediarize: {n} speakers, {} lines relabelled, {} without a span",
                        st.relabelled,
                        st.no_span
                    ),
                    Err(e) => tracing::warn!("rediarize failed, live labels kept: {e}"),
                },
            );
        }
        #[cfg(not(feature = "parakeet"))]
        let _ = wav;
    }

    fn show_summary_home(&mut self) {
        if self.config.summary != supervox_agent::types::SummaryMode::External {
            return;
        }
        self.live_state.summary_title = match self.live_log.session_name() {
            Some(name) => format!(" Summary ← sessions/{name}/summary.md "),
            None => " Summary ← agent ".into(),
        };
    }

    pub fn new(mode: Mode, config: Config) -> Self {
        let status = match &mode {
            Mode::Live => "Live mode — press Space to start recording".into(),
            Mode::Analysis { file } => format!("Analysis mode — {file}"),
            Mode::Agent => "Agent mode — type a question".into(),
            Mode::History { .. } => "Call history".into(),
            Mode::Sessions { .. } => "Sessions".into(),
        };

        let analysis_file = match &mode {
            Mode::Analysis { file } => file.clone(),
            _ => String::new(),
        };

        let sessions =
            matches!(mode, Mode::Sessions { .. }).then(crate::sessions::browser::Browser::open);
        let (audio_event_tx, audio_event_rx) = mpsc::unbounded_channel();
        let (app_event_tx, app_event_rx) = mpsc::unbounded_channel();
        let mut live_state = modes::live::LiveState {
            agent_name: config.agent_name.clone(),
            ..Default::default()
        };
        let effective_stt = crate::audio::effective_stt_backend(&config);
        if effective_stt == supervox_agent::types::SttBackend::Whisper {
            live_state.stt_backend = format!("whisper ({})", config.whisper_model);
        } else {
            live_state.stt_backend = effective_stt.to_string();
        }
        live_state.mic_device = config.mic_device.clone();
        {
            use supervox_agent::types::SummaryMode;
            let (title, raw) = match config.summary {
                SummaryMode::Internal => (
                    format!(" Rolling Summary ({}) ", config.effective_model()),
                    false,
                ),
                // The session folder is named once a recording starts (show_summary_home)
                SummaryMode::External => (" Summary ← agent ".to_string(), true),
                SummaryMode::Off => (" Summary (off) ".to_string(), true),
            };
            live_state.summary_title = title;
            live_state.summary_raw = raw;
        }

        let mut app = Self {
            mode,
            running: true,
            status,
            config,
            live_state,
            analysis_state: modes::analysis::AnalysisState::new(&analysis_file),
            agent_state: modes::agent::AgentState::default(),
            history_state: None,
            sessions,
            show_help: false,
            status_error: None,
            audio: AudioPipeline::default(),
            audio_event_rx,
            audio_event_tx,
            translate_tx: None,
            summary_tx: None,
            live_log: crate::live_log::LiveLog::default(),
            speaker_map: crate::live_log::SpeakerMap::default(),
            summary_watch_stop: None,
            source_picker: None,
            watch: None,
            app_event_rx,
            app_event_tx,
        };

        // Load call file for analysis mode — use cached analysis or trigger LLM
        if !analysis_file.is_empty() {
            app.analysis_state.load_from_call(&analysis_file);
            let calls_dir = supervox_agent::storage::default_calls_dir();
            if !app.analysis_state.try_load_cached(&calls_dir)
                && let Some(transcript) = app.analysis_state.get_transcript()
            {
                app.analysis_state.loading = true;
                app.spawn_analysis(transcript);
            }
        }

        app
    }

    /// ` [MODE] status | ?=help q=quit`; over the browser, the recording behind it.
    fn status_line(&self) -> String {
        let rec = if self.live_state.is_recording {
            let secs = self.live_state.elapsed_secs();
            format!(" ● REC {}:{:02} |", secs / 60, secs % 60)
        } else {
            String::new()
        };
        let keys = match self.mode {
            Mode::Sessions { .. } => "?=help Esc=back",
            _ => "?=help q=quit",
        };
        format!("{rec} [{}] {} | {keys}", self.mode_label(), self.status)
    }

    fn mode_label(&self) -> &str {
        match &self.mode {
            Mode::Live => "LIVE",
            Mode::Analysis { .. } => "ANALYSIS",
            Mode::Agent => "AGENT",
            Mode::History { .. } => "HISTORY",
            Mode::Sessions { .. } => "SESSIONS",
        }
    }

    /// Spawn async LLM analysis for the given transcript.
    pub fn spawn_analysis(&self, transcript: String) {
        let tx = self.app_event_tx.clone();
        if !self.config.analysis_available() {
            let _ = tx.send(AppEvent::AnalysisError(
                "No built-in LLM (set OPENAI_API_KEY or llm_backend = \"ollama\"). \
                 The call is saved in ~/.supervox/calls; analyse it with your agent."
                    .into(),
            ));
            return;
        }
        let model = self.config.effective_model().to_string();
        tokio::spawn(async move {
            match crate::analysis_pipeline::analyze_transcript(&transcript, &model).await {
                Ok(analysis) => {
                    let _ = tx.send(AppEvent::AnalysisReady(analysis));
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::AnalysisError(e));
                }
            }
        });
    }

    /// Spawn async follow-up draft generation.
    pub fn spawn_follow_up(&self) {
        let analysis = CallAnalysis {
            summary: self.analysis_state.summary.clone().unwrap_or_default(),
            action_items: self
                .analysis_state
                .action_items
                .iter()
                .map(|d| supervox_agent::types::ActionItem {
                    description: d.clone(),
                    assignee: None,
                    deadline: None,
                })
                .collect(),
            follow_up_draft: None,
            decisions: self.analysis_state.decisions.clone(),
            open_questions: self.analysis_state.open_questions.clone(),
            mood: supervox_agent::types::Mood::Neutral,
            themes: self.analysis_state.themes.clone(),
        };
        let analysis_json = serde_json::to_string(&analysis).unwrap_or_default();
        let language = self.config.my_language.clone();
        let model = self.config.effective_model().to_string();
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            match crate::analysis_pipeline::draft_follow_up(&analysis_json, &language, &model).await
            {
                Ok(text) => {
                    let _ = tx.send(AppEvent::FollowUpReady(text));
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::FollowUpError(e));
                }
            }
        });
    }

    fn process_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::AnalysisReady(analysis) => {
                // Persist analysis and update call tags
                if let Some(call_id) = &self.analysis_state.call_id {
                    let calls_dir = supervox_agent::storage::default_calls_dir();
                    if let Err(e) =
                        supervox_agent::storage::save_analysis(&calls_dir, call_id, &analysis)
                    {
                        tracing::warn!("Failed to save analysis: {e}");
                    }
                    if let Err(e) = supervox_agent::storage::update_call_tags(
                        &calls_dir,
                        call_id,
                        &analysis.themes,
                    ) {
                        tracing::warn!("Failed to update call tags: {e}");
                    }
                }
                self.analysis_state.populate_from_analysis(&analysis);
                self.status = "Analysis complete".into();
            }
            AppEvent::AnalysisError(e) => {
                self.analysis_state.error = Some(e.clone());
                self.analysis_state.loading = false;
                self.status_error =
                    Some((format!("Analysis error: {e}"), std::time::Instant::now()));
            }
            AppEvent::FollowUpReady(text) => {
                self.analysis_state.follow_up = Some(text);
                self.status = "Follow-up draft ready".into();
            }
            AppEvent::FollowUpError(e) => {
                self.status_error =
                    Some((format!("Follow-up error: {e}"), std::time::Instant::now()));
            }
            AppEvent::AgentChunk(text) => {
                self.agent_state.push_assistant_chunk(&text);
            }
            AppEvent::AgentDone => {
                self.agent_state.finish_response();
            }
            AppEvent::AgentError(e) => {
                self.agent_state.push_error(&e);
                self.status_error = Some((format!("Agent error: {e}"), std::time::Instant::now()));
            }
        }
    }

    fn process_audio_event(&mut self, event: AudioEvent) {
        match event {
            AudioEvent::Level { source, level } => match source {
                AudioSource::Mic => self.live_state.mic_level = level,
                AudioSource::System => self.live_state.system_level = level,
            },
            AudioEvent::Ducking(ducked) => {
                self.live_state.is_ducked = ducked;
            }
            AudioEvent::Transcript {
                source,
                text,
                is_final,
                speaker,
                span,
                embedding,
            } => {
                if is_final {
                    if !text.trim().is_empty()
                        && let Some(w) = &mut self.watch
                    {
                        w.speech();
                    }
                    if let (Some(emb), Some(session)) = (&embedding, self.live_log.session()) {
                        let raw = crate::audio::speaker_label(
                            &source,
                            speaker.as_ref(),
                            &self.config.agent_name,
                        );
                        crate::voices::record(session, &raw, span, emb);
                    }
                    self.speaker_map
                        .refresh(self.live_log.live(), self.live_log.session());
                    let speaker = self.speaker_map.relabel(speaker, &self.config.agent_name);
                    self.live_state
                        .push_final_transcript(source.clone(), &text, speaker.clone());
                    // Feed into translation + summary pipelines
                    if !text.is_empty() {
                        let label = crate::audio::speaker_label(
                            &source,
                            speaker.as_ref(),
                            &self.config.agent_name,
                        );
                        self.live_log.transcript_span(
                            self.live_state.elapsed_secs(),
                            &label,
                            &text,
                            span,
                        );
                        if let Some(tx) = &self.translate_tx {
                            let _ = tx.send((
                                format!(
                                    "{}-{}",
                                    source.label(),
                                    self.live_state.transcript_count()
                                ),
                                text.clone(),
                            ));
                        }
                        if let Some(tx) = &self.summary_tx {
                            let _ = tx.send(format!("{label}: {text}"));
                        }
                    }
                } else {
                    self.live_state.update_delta(source, &text);
                }
            }
            AudioEvent::Translation { source_id, text } => {
                // Parse source from source_id (format: "You-N" or "Them-N")
                let source = if source_id.starts_with("You") {
                    AudioSource::Mic
                } else {
                    AudioSource::System
                };
                self.live_state.push_translation(source, &text);
            }
            AudioEvent::Summary(text) => {
                self.live_log.summary(&text);
                self.live_state.set_summary(&text);
            }
            AudioEvent::Error(e) => {
                self.status = format!("Error: {e}");
            }
            AudioEvent::Stopped {
                transcript,
                duration_secs,
                audio_path,
            } => {
                // Take bookmarks from LiveState (pipeline doesn't know about them)
                let bookmarks = std::mem::take(&mut self.live_state.bookmarks);
                self.live_state.stop_recording();
                let calls_dir = supervox_agent::storage::default_calls_dir();
                match crate::audio::save_recorded_call(
                    &transcript,
                    duration_secs,
                    &calls_dir,
                    audio_path.as_deref(),
                    &bookmarks,
                ) {
                    Ok(call_id) => {
                        // The call's WAV (empty id: nothing saved), linked from the session folder
                        let wav = (!call_id.is_empty())
                            .then(|| supervox_agent::storage::load_call(&calls_dir, &call_id).ok())
                            .flatten()
                            .and_then(|c| c.audio_path);
                        self.live_log
                            .stop(Some(&call_id.to_string()), wav.as_deref());
                        self.spawn_rediarize(wav.as_deref());
                        self.show_summary_home();
                        let kept = self
                            .live_log
                            .keep_with_call(&calls_dir, &call_id.to_string());
                        if transcript.is_empty() {
                            self.status = "Recording stopped (no speech detected)".into();
                        } else if self.config.summary
                            != supervox_agent::types::SummaryMode::Internal
                            || !self.config.analysis_available()
                        {
                            // An outside agent owns the analysis, or there is no LLM to run it:
                            // save and hand off instead of opening an error screen.
                            self.status = format!(
                                "Saved ({:.0}s, +{} live files) in {}; analysis is your agent's",
                                duration_secs,
                                kept.len(),
                                calls_dir.display()
                            );
                        } else {
                            self.status = format!(
                                "Call saved ({:.0}s) — switching to Analysis",
                                duration_secs
                            );
                            // Auto-flow: switch to Analysis mode + trigger LLM analysis
                            let call_file = crate::audio::last_saved_call_path(&calls_dir);
                            if let Some(path) = call_file {
                                let file = path.to_string_lossy().to_string();
                                self.analysis_state = modes::analysis::AnalysisState::new(&file);
                                self.analysis_state.load_from_call(&file);
                                self.analysis_state.loading = true;
                                self.mode = Mode::Analysis { file };
                                // Spawn LLM analysis with the transcript
                                self.spawn_analysis(transcript.clone());
                            }
                        }
                    }
                    Err(e) => {
                        self.live_log.stop(None, None);
                        self.show_summary_home();
                        self.status = format!("Save error: {e}");
                    }
                }
            }
        }
    }
}

/// Run the TUI application.
pub async fn run(mode: Mode) -> Result<()> {
    run_with(mode, |_| {}).await
}

/// Run with `tweak` applied to the loaded config (command-line flags beat `config.toml`).
pub async fn run_with(mode: Mode, tweak: impl FnOnce(&mut Config)) -> Result<()> {
    setup_panic_hook();
    let mut terminal = init_terminal()?;

    let config_path = supervox_agent::storage::default_config_path();
    let config = supervox_agent::storage::load_config(&config_path)
        .map_err(|e| anyhow::anyhow!("Config error: {e}"))?;
    let mut config = config;
    tweak(&mut config);

    let mut app = App::new(mode, config);
    let pick_source = matches!(app.mode, Mode::Live)
        && !voxkit::system_audio::uses_network_source()
        && std::env::var("SUPERVOX_NO_PICKER").is_err();
    if pick_source {
        app.source_picker = Some(crate::source_picker::SourcePicker::discover(
            app.config.mic_device.as_deref(),
        ));
    } else if matches!(app.mode, Mode::Live) && app.config.auto_record {
        start_recording(&mut app);
    }

    while app.running {
        terminal.draw(|f| {
            let area = f.area();

            match &app.mode {
                Mode::Live => {
                    modes::live::render(f, area, &mut app.live_state);
                    if let Some(picker) = &mut app.source_picker {
                        picker.render(f, area);
                    }
                    // Show error overlay on status bar area if present
                    if let Some((err, when)) = &app.status_error
                        && when.elapsed().as_secs() < 5
                    {
                        let status_area =
                            Layout::vertical([Constraint::Min(3), Constraint::Length(1)])
                                .areas::<2>(area)[1];
                        let err_bar = Paragraph::new(Line::from(format!(" {err} ")))
                            .style(Style::default().fg(Color::White).bg(Color::Red));
                        f.render_widget(err_bar, status_area);
                    }
                }
                _ => {
                    let [main_area, status_area] =
                        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);

                    match &app.mode {
                        Mode::Analysis { .. } => modes::analysis::render(f, main_area, &app),
                        Mode::Agent => modes::agent::render(f, main_area, &app),
                        Mode::History { .. } => {
                            if let Some(hs) = &app.history_state {
                                modes::history::render(f, main_area, hs);
                                modes::history::render_tag_filter(f, main_area, hs);
                            }
                        }
                        Mode::Sessions { .. } => {
                            if let Some(b) = &mut app.sessions {
                                b.render(f, main_area);
                            }
                        }
                        Mode::Live => unreachable!(),
                    }

                    // Show error in red if active, otherwise normal status
                    let (status_text, status_style) = if let Some((err, when)) = &app.status_error {
                        if when.elapsed().as_secs() < 5 {
                            (
                                format!(" [{}] {} ", app.mode_label(), err),
                                Style::default().fg(Color::White).bg(Color::Red),
                            )
                        } else {
                            (
                                app.status_line(),
                                Style::default().fg(Color::White).bg(Color::DarkGray),
                            )
                        }
                    } else {
                        (
                            app.status_line(),
                            Style::default().fg(Color::White).bg(Color::DarkGray),
                        )
                    };
                    let status = Paragraph::new(Line::from(status_text)).style(status_style);
                    f.render_widget(status, status_area);
                }
            }

            // Help overlay on top of everything
            if app.show_help {
                crate::help::render_help(f, area, app.mode_label());
            }
        })?;

        // Auto-clear expired status errors
        if let Some((_, when)) = &app.status_error
            && when.elapsed().as_secs() >= 5
        {
            app.status_error = None;
        }

        // Process audio events (non-blocking)
        while let Ok(event) = app.audio_event_rx.try_recv() {
            app.process_audio_event(event);
        }

        if app.live_state.is_recording {
            app.live_log.heartbeat_if_due();
            apply_guard(&mut app);
        }

        // Process app events (analysis, follow-up, agent)
        while let Ok(event) = app.app_event_rx.try_recv() {
            app.process_app_event(event);
        }

        if let Some(b) = &mut app.sessions {
            b.poll();
        }

        // Poll terminal events
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) => handle_key(&mut app, key),
            Event::Mouse(mouse) => handle_mouse(&mut app, mouse),
            _ => {}
        }
    }

    restore_terminal()?;
    Ok(())
}

/// One key press, routed by mode.
fn handle_key(app: &mut App, key: crossterm::event::KeyEvent) {
    // Ctrl+C always quits
    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
        app.audio.stop();
        app.running = false;
        return;
    }

    // The source list owns the keyboard until a source is picked or it is dismissed
    if let Some(picker) = &mut app.source_picker {
        if let Some(result) = picker.handle_key(key) {
            app.source_picker = None;
            apply_source(app, result);
        }
        return;
    }

    // Any key dismisses help overlay
    if app.show_help {
        app.show_help = false;
        return;
    }

    // The browser types `?`, `q` and Esc into its own query and views
    if matches!(app.mode, Mode::Sessions { .. }) {
        handle_sessions_key(app, key);
        return;
    }

    // `?` toggles help overlay
    if key.code == KeyCode::Char('?') {
        app.show_help = true;
        return;
    }

    // Esc in History returns to previous mode; elsewhere quits
    if key.code == KeyCode::Esc {
        if let Mode::History { return_to } = &app.mode {
            let return_mode = return_to.clone();
            app.mode = *return_mode;
            app.history_state = None;
            app.status = "Back".into();
        } else if !app.live_state.is_recording {
            app.running = false;
        }
        return;
    }

    // Mode-specific handling
    match &app.mode {
        Mode::Live => {
            // q quits only when not recording
            if key.code == KeyCode::Char('q') && !app.live_state.is_recording {
                app.running = false;
            } else {
                handle_live_key(app, key);
            }
        }
        Mode::Analysis { .. } => {
            if key.code == KeyCode::Char('q') {
                app.running = false;
            } else {
                modes::analysis::handle_key(app, key);
            }
        }
        Mode::Agent => {
            // In agent mode, all keys go to input handler (no 'q' quit)
            modes::agent::handle_key(app, key);
        }
        Mode::History { .. } => {
            handle_history_key(app, key);
        }
        Mode::Sessions { .. } => unreachable!("handled above"),
    }
}

/// The sessions browser over the current mode; recording (if any) carries on behind it.
pub fn open_sessions(app: &mut App) {
    app.sessions = Some(crate::sessions::browser::Browser::open());
    let return_mode = app.mode.clone();
    app.mode = Mode::Sessions {
        return_to: Some(Box::new(return_mode)),
    };
    app.status = "Sessions".into();
}

fn handle_sessions_key(app: &mut App, key: crossterm::event::KeyEvent) {
    use crate::sessions::browser::BrowserAction;
    let Some(b) = &mut app.sessions else {
        return;
    };
    match b.handle_key(key) {
        BrowserAction::None => {}
        BrowserAction::Help => app.show_help = true,
        BrowserAction::Back => {
            app.sessions = None;
            match &app.mode {
                Mode::Sessions {
                    return_to: Some(prev),
                } => {
                    app.mode = (**prev).clone();
                    app.status = "Back".into();
                }
                _ => app.running = false,
            }
        }
    }
}

fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    match app.mode {
        Mode::Live => app.live_state.handle_mouse(mouse),
        Mode::Sessions { .. } => {
            if let Some(b) = &mut app.sessions {
                b.handle_mouse(mouse);
            }
        }
        _ => {}
    }
}

pub fn open_history(app: &mut App) {
    let calls_dir = supervox_agent::storage::default_calls_dir();
    let calls = supervox_agent::storage::list_calls(&calls_dir).unwrap_or_default();
    let analyzed_ids: std::collections::HashSet<String> = calls
        .iter()
        .filter(|c| {
            supervox_agent::storage::load_analysis(&calls_dir, &c.id)
                .ok()
                .flatten()
                .is_some()
        })
        .map(|c| c.id.clone())
        .collect();
    app.history_state =
        Some(modes::history::CallHistoryState::new(calls).with_analyzed_ids(analyzed_ids));
    let return_mode = app.mode.clone();
    app.mode = Mode::History {
        return_to: Box::new(return_mode),
    };
    app.status = "Call history".into();
}

fn handle_history_key(app: &mut App, key: crossterm::event::KeyEvent) {
    // Handle tag filter popup keys
    if let Some(hs) = &mut app.history_state
        && hs.show_tag_filter
    {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if hs.tag_cursor > 0 {
                    hs.tag_cursor -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if hs.tag_cursor + 1 < hs.available_tags.len() {
                    hs.tag_cursor += 1;
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                if let Some(tc) = hs.available_tags.get(hs.tag_cursor).cloned() {
                    hs.toggle_tag(&tc.theme);
                    let count = hs.active_tags.len();
                    app.status = if count > 0 {
                        format!("{count} tag filter(s) active")
                    } else {
                        "Filters cleared".into()
                    };
                }
            }
            KeyCode::Char('t') | KeyCode::Esc => {
                hs.show_tag_filter = false;
            }
            _ => {}
        }
        return;
    }

    // Handle delete confirmation state first
    if let Some(hs) = &mut app.history_state
        && hs.confirm_delete
    {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let call_id = hs.selected().map(|c| c.id.clone());
                if let Some(id) = call_id {
                    let calls_dir = supervox_agent::storage::default_calls_dir();
                    match supervox_agent::storage::delete_call(&calls_dir, &id) {
                        Ok(()) => {
                            hs.calls.remove(hs.cursor);
                            if hs.cursor > 0 && hs.cursor >= hs.calls.len() {
                                hs.cursor = hs.calls.len().saturating_sub(1);
                            }
                            app.status = format!("Deleted call {id}");
                        }
                        Err(e) => {
                            app.status = format!("Delete failed: {e}");
                        }
                    }
                }
                hs.confirm_delete = false;
            }
            _ => {
                // Any other key cancels
                hs.confirm_delete = false;
                app.status = "Delete cancelled".into();
            }
        }
        return;
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(hs) = &mut app.history_state {
                hs.move_up();
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(hs) = &mut app.history_state {
                hs.move_down();
            }
        }
        KeyCode::Char('t') => {
            if let Some(hs) = &mut app.history_state
                && !hs.available_tags.is_empty()
            {
                hs.show_tag_filter = true;
                hs.tag_cursor = 0;
            }
        }
        KeyCode::Char('d') => {
            if let Some(hs) = &mut app.history_state
                && !hs.calls.is_empty()
            {
                hs.confirm_delete = true;
                app.status = "Delete this call? Press 'y' to confirm".into();
            }
        }
        KeyCode::Enter => {
            // Open selected call in analysis mode
            if let Some(hs) = &app.history_state
                && let Some(call) = hs.selected()
            {
                let calls_dir = supervox_agent::storage::default_calls_dir();
                let file = calls_dir
                    .join(format!("{}.json", call.id))
                    .to_string_lossy()
                    .to_string();
                app.analysis_state = modes::analysis::AnalysisState::new(&file);
                app.analysis_state.load_from_call(&file);
                app.mode = Mode::Analysis { file: file.clone() };
                app.history_state = None;
                // Use cached analysis or spawn LLM
                if !app.analysis_state.try_load_cached(&calls_dir)
                    && let Some(transcript) = app.analysis_state.get_transcript()
                {
                    app.analysis_state.loading = true;
                    app.spawn_analysis(transcript);
                }
            }
        }
        KeyCode::Char('q') => {
            app.running = false;
        }
        _ => {}
    }
}

/// Act on the limits of the running recording: warn, stop saving audio, or stop gracefully
/// (the same path as the user's stop: stream, summary and call json are saved).
fn apply_guard(app: &mut App) {
    use crate::guard::Verdict;
    let Some(watch) = &mut app.watch else {
        return;
    };
    for v in watch.tick(&supervox_agent::storage::data_dir()) {
        match v {
            Verdict::Warn(m) => {
                app.live_log.warning(&m);
                app.status_error = Some((m, std::time::Instant::now()));
            }
            Verdict::AudioOff(m) => {
                app.audio.stop_saving_audio();
                app.live_log.warning(&m);
                app.status_error = Some((m, std::time::Instant::now()));
            }
            Verdict::Stop(m) => {
                app.live_log.warning(&m);
                stop_recording(app);
                app.status = format!("Stopping: {m}");
                return;
            }
        }
    }
}

/// Start recording: audio pipeline + intelligence pipelines.
fn start_recording(app: &mut App) {
    let tx = app.audio_event_tx.clone();
    let calls_dir = supervox_agent::storage::default_calls_dir();
    // Before recording: below 5 GB free refuse, below 10 GB keep the transcript only.
    let free = crate::guard::free_bytes(&supervox_agent::storage::data_dir());
    if free.is_some_and(|f| f < crate::guard::STOP_BELOW) {
        app.status_error = Some((
            format!(
                "Not recording: only {:.1} GB free (need 5 GB)",
                free.unwrap_or(0) as f64 / crate::guard::GB as f64
            ),
            std::time::Instant::now(),
        ));
        return;
    }
    let audio_off = free.is_some_and(|f| f < crate::guard::AUDIO_OFF_BELOW);
    match app.audio.start(tx, &app.config, calls_dir, audio_off) {
        Ok(()) => {
            app.watch = Some(crate::guard::Watch::start(
                crate::guard::Limits::from_config(
                    app.config.max_hours,
                    app.config.idle_stop_minutes,
                ),
            ));

            app.live_state.start_recording();
            app.live_log.start(
                &app.live_state.stt_backend,
                app.config.mic_device.as_deref(),
            );
            if audio_off {
                app.live_log
                    .warning("low disk: audio is not saved, transcript only");
            }
            app.status = format!("Recording... stream: {}", app.live_log.path().display());

            // Start translation pipeline (skip if translate = false)
            if app.config.translate {
                let (tr_tx, tr_rx) = mpsc::unbounded_channel();
                crate::intelligence::start_translation_pipeline(
                    &app.config,
                    tr_rx,
                    app.audio_event_tx.clone(),
                );
                app.translate_tx = Some(tr_tx);
            }

            // Summary: built-in LLM, an outside agent via summary.md, or nothing
            match app.config.summary {
                supervox_agent::types::SummaryMode::Internal => {
                    let (sum_tx, sum_rx) = mpsc::unbounded_channel();
                    crate::intelligence::start_summary_pipeline(
                        &app.config,
                        sum_rx,
                        app.audio_event_tx.clone(),
                    );
                    app.summary_tx = Some(sum_tx);
                }
                supervox_agent::types::SummaryMode::External => {
                    app.show_summary_home();
                    if let Some(session) = app.live_log.session() {
                        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                        crate::live_log::watch_external_summary(
                            app.audio_event_tx.clone(),
                            stop.clone(),
                            app.live_log.live().to_path_buf(),
                            session.to_path_buf(),
                        );
                        app.summary_watch_stop = Some(stop);
                    }
                }
                supervox_agent::types::SummaryMode::Off => {}
            }
        }
        Err(e) => {
            app.status_error = Some((format!("Error: {e}"), std::time::Instant::now()));
        }
    }
}

/// Stop recording: audio pipeline + intelligence pipelines.
fn stop_recording(app: &mut App) {
    app.watch = None;
    app.audio.stop();
    // Drop intelligence pipeline senders to stop background tasks
    app.translate_tx = None;
    app.summary_tx = None;
    if let Some(stop) = app.summary_watch_stop.take() {
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    app.status = "Stopping...".into();
}

/// Cycle to the next input device (idle only). Takes effect on the next recording.
/// Apply the picked source, then start recording when `auto_record` is on.
fn apply_source(app: &mut App, choice: Option<crate::source_picker::Choice>) {
    use crate::source_picker::{Choice, is_glasses};
    match choice {
        Some(Choice::Mic(m)) => {
            let glasses = m.as_deref().is_some_and(is_glasses);
            app.config.mic_device = m.clone();
            app.live_state.mic_device = m;
            // A mic pick drops a stream picked earlier in this run.
            // SAFETY: UI thread, the pipeline is stopped while the list is open.
            unsafe { std::env::remove_var(voxkit::system_audio::AUDIO_URL_ENV) };
            let path = supervox_agent::storage::default_config_path();
            if let Err(e) = supervox_agent::storage::save_default_config(&path, &app.config) {
                tracing::warn!("could not persist mic_device to {}: {e}", path.display());
            }
            if glasses
                && std::env::var("SUPERVOX_STT_BACKEND").is_err()
                && !crate::audio::parakeet_speaks(&app.config.my_language)
            {
                // SAFETY: set on the UI thread before the audio pipeline starts reading it.
                unsafe { std::env::set_var("SUPERVOX_STT_BACKEND", "whisper") };
            }
        }
        Some(Choice::Stream(url)) => {
            // SAFETY: as above — before start_recording spawns the capture threads.
            unsafe { std::env::set_var(voxkit::system_audio::AUDIO_URL_ENV, &url) };
            if std::env::var("SUPERVOX_STT_BACKEND").is_err()
                && !crate::audio::parakeet_speaks(&app.config.my_language)
            {
                unsafe { std::env::set_var("SUPERVOX_STT_BACKEND", "whisper") };
            }
        }
        None => {}
    }
    if app.config.auto_record {
        start_recording(app);
    }
}

/// Add bookmark at current recording position.
fn add_bookmark(app: &mut App) {
    let bm = app.live_state.add_bookmark();
    let secs = bm.timestamp_secs as u64;
    let mins = secs / 60;
    let s = secs % 60;
    app.status = format!("Bookmark added ({mins}:{s:02})");
    // Insert visual marker in transcript
    app.live_state.lines.push(modes::live::TranscriptLine {
        source: crate::audio::AudioSource::Mic,
        text: format!("▶ Bookmark at {mins}:{s:02}"),
        is_translation: false,
        speaker: None,
    });
}

fn handle_live_key(app: &mut App, key: crossterm::event::KeyEvent) {
    match key.code {
        KeyCode::Char('h') if !app.live_state.is_recording => {
            open_history(app);
        }
        // `m` opens the source list (stops a running recording first; picking starts a new one)
        KeyCode::Char('m') => {
            if app.live_state.is_recording {
                stop_recording(app);
            }
            app.source_picker = Some(crate::source_picker::SourcePicker::discover(
                app.config.mic_device.as_deref(),
            ));
        }
        // Space toggles record/stop
        KeyCode::Char(' ') | KeyCode::Char('r') if !app.live_state.is_recording => {
            start_recording(app);
        }
        KeyCode::Char(' ') | KeyCode::Char('s') if app.live_state.is_recording => {
            stop_recording(app);
        }
        // Enter and 'b' add bookmark during recording
        KeyCode::Enter | KeyCode::Char('b') if app.live_state.is_recording => {
            add_bookmark(app);
        }
        KeyCode::Char('/') | KeyCode::Char('o') => open_sessions(app),
        _ => {
            app.live_state.handle_scroll_key(key);
        }
    }
}
