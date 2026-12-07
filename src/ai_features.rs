//! The AI server (#241). Settings → AI is where the user sets it up, for the
//! app's AI features and translation by a model, and saves their own prompts.
//! The card above a conversation shows its summary, or the answer to a prompt
//! on text the user selected; the reading-pane AI bar stays at the bottom for
//! one-tap drafts and summaries; and the composer's writing tools take their
//! prompts from here too. Nothing is preset, and nothing goes to the server
//! until the user uses a feature.

use super::*;
use flectar_mail_core::Core;
use flectar_mail_core::error::CoreError;
use flectar_mail_core::models::{AiPrompt, AiSettings};
use slint::SharedString;

struct Env {
    app: slint::Weak<AppWindow>,
    state: Rc<RefCell<InboxState>>,
    runtime: tokio::runtime::Handle,
}

/// What the card asked the server for, to ask again.
#[derive(Clone)]
enum Request {
    Summary(i64),
    Answer { instruction: String, text: String },
}

thread_local! {
    static ENV: RefCell<Option<Env>> = const { RefCell::new(None) };
    /// The settings as last loaded.
    static SETTINGS: RefCell<AiSettings> = RefCell::new(AiSettings::default());
    /// The prompts Settings shows, as saved when they came in: a refresh
    /// keeps what the user is typing unless the saved ones changed.
    static SHOWN_PROMPTS: RefCell<Option<Vec<AiPrompt>>> = const { RefCell::new(None) };
    /// The models a server offered, in the order Settings lists them, and
    /// that server's address.
    static MODELS: RefCell<(String, Vec<String>)> = const { RefCell::new((String::new(), Vec::new())) };
    /// Each reader's card.
    static CARDS: PerReader<Card> = const { PerReader::new() };
    /// Each reader's bottom AI bar.
    static BARS: PerReader<Bar> = const { PerReader::new() };
    /// Counts what the cards asked for, to tell an answer from those asked
    /// for before.
    static GENERATION: Cell<u64> = const { Cell::new(0) };
}

/// What a reader's card is about.
#[derive(Clone, Default)]
struct Card {
    /// The conversation the reader shows, and what tells it from others: its
    /// thread, or the message when it has none.
    shown_thread: Option<i64>,
    shown_key: Option<i64>,
    /// The conversation the card is for, what it asked, and which of the
    /// cards' questions that was.
    key: Option<i64>,
    request: Option<Request>,
    generation: u64,
}

fn card(key: ReaderKey) -> Card {
    CARDS.with(|cards| cards.get(key)).unwrap_or_default()
}

fn update_card(key: ReaderKey, change: impl FnOnce(&mut Card)) {
    let mut card = card(key);
    change(&mut card);
    CARDS.with(|cards| cards.set(key, card));
}

fn next_generation() -> u64 {
    let generation = GENERATION.get() + 1;
    GENERATION.set(generation);
    generation
}

/// The reader `key`, while its window is open.
fn reader_of(key: ReaderKey) -> Option<ReaderRef> {
    ENV.with_borrow(|env| {
        env.as_ref()
            .and_then(|env| key.host(&env.app))
            .and_then(|host| host.upgrade())
    })
}

fn core(state: &Rc<RefCell<InboxState>>) -> Option<Arc<Core>> {
    state.borrow().core.as_ref().map(|core| core.file_core())
}

/// What went wrong with the server, as Settings names it, with what the
/// server said when that's all there is.
fn failure(error: &CoreError) -> (&'static str, String) {
    match error {
        CoreError::Offline => ("offline", String::new()),
        CoreError::AiNotConfigured => ("model", String::new()),
        CoreError::Other(message)
            if message.contains("require HTTPS")
                || message.contains("invalid AI endpoint URL")
                || message.contains("has no host")
                || message.contains("credentials or fragments") =>
        {
            ("address", String::new())
        }
        CoreError::Other(message)
            if message.starts_with("ai api error 401")
                || message.starts_with("ai api error 403") =>
        {
            ("key", String::new())
        }
        other => ("service", other.to_string()),
    }
}

/// What went wrong, for a notice outside Settings.
pub(super) fn failure_notice(error: &CoreError) -> UiMessage {
    if matches!(error, CoreError::AiNotConfigured) {
        return UiMessage::plain("Set up an AI server in Settings to use AI features.");
    }
    match failure(error) {
        ("offline", _) => UiMessage::plain(
            "The AI server can't be reached. Check its address in Settings and that it's running.",
        ),
        ("address", _) => UiMessage::plain(
            "The AI server's address in Settings has to start with https://, or with http://localhost for a server on this computer.",
        ),
        ("key", _) => UiMessage::plain("The AI server didn't accept the key in Settings."),
        (_, detail) => UiMessage::detail(
            "The AI server didn't answer as expected. It said: {}",
            detail,
        ),
    }
}

/// Runs `work` with the core on the runtime and `then` with its result on
/// the UI thread.
fn with_core<T: Send + 'static>(
    work: impl FnOnce(Arc<Core>) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>
    + 'static,
    then: impl FnOnce(&AppWindow, T) + Send + 'static,
) {
    ENV.with_borrow(|env| {
        let Some(env) = env else { return };
        let Some(core) = core(&env.state) else { return };
        let weak = env.app.clone();
        let future = work(core);
        env.runtime.spawn(async move {
            let result = future.await;
            let _ = weak.upgrade_in_event_loop(move |app| then(&app, result));
        });
    });
}

fn strings(list: impl IntoIterator<Item = impl AsRef<str>>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        list.into_iter()
            .map(|item| SharedString::from(item.as_ref()))
            .collect::<Vec<_>>(),
    ))
}

/// Opens Settings at the AI page.
pub(super) fn open_settings(app: &AppWindow) {
    app.set_settings_tab("AI".into());
    app.invoke_open_settings();
}

// ---- For translation, the card and the composer -----------------------------

/// An AI server and model are set up.
pub(super) fn ready() -> bool {
    SETTINGS.with_borrow(AiSettings::ready)
}

/// The names of the user's prompts, as menus list them.
pub(super) fn prompt_names() -> ModelRc<SharedString> {
    SETTINGS.with_borrow(|settings| strings(settings.prompts.iter().map(|prompt| &prompt.name)))
}

fn prompt(index: i32) -> Option<String> {
    let index = usize::try_from(index).ok()?;
    SETTINGS.with_borrow(|settings| {
        settings
            .prompts
            .get(index)
            .map(|prompt| prompt.instruction.clone())
    })
}

/// What Proofread (-1), a built-in chip (-2..=-5), or the user's prompt `index`
/// asks of a draft.
pub(super) fn instruction(index: i32) -> Option<String> {
    flectar_mail_core::ai::builtin_writing_instruction(index)
        .map(str::to_owned)
        .or_else(|| prompt(index))
}

/// What a chip asks for in the reading pane bar.
fn bar_instruction(index: i32) -> Option<String> {
    instruction(index)
}

/// The bottom AI bar's state for one reader.
#[derive(Default)]
struct Bar {
    shown_key: Option<i64>,
    shown_thread: Option<i64>,
    shown_message_id: i32,
    sender_name: String,
    generation: u64,
    request: Option<BarRequest>,
    abort: Option<tokio::task::AbortHandle>,
}

impl Clone for Bar {
    fn clone(&self) -> Self {
        Self {
            shown_key: self.shown_key,
            shown_thread: self.shown_thread,
            shown_message_id: self.shown_message_id,
            sender_name: self.sender_name.clone(),
            generation: self.generation,
            request: self.request.clone(),
            abort: None,
        }
    }
}

/// What the reading-pane bar last asked the server for.
#[derive(Clone)]
enum BarRequest {
    Draft { instruction: String },
    Summarize,
    Rewrite { instruction: String },
}

fn bar_of(key: ReaderKey) -> Bar {
    BARS.with(|bars| bars.get(key)).unwrap_or_default()
}

fn update_bar(key: ReaderKey, change: impl FnOnce(&mut Bar)) {
    let mut bar = bar_of(key);
    change(&mut bar);
    BARS.with(|bars| bars.set(key, bar));
}

fn sync_bar_ready(reader: &ReaderRef) {
    let ui = reader.global::<AiReadingBar>();
    ui.set_ready(ready());
    ui.set_prompt_names(prompt_names());
}

// ---- The reading-pane AI bar -----------------------------------------------

fn cancel_bar_work(key: ReaderKey) {
    update_bar(key, |bar| {
        if let Some(abort) = bar.abort.take() {
            abort.abort();
        }
    });
}

fn reset_bar_ui(reader: &ReaderRef) {
    let ui = reader.global::<AiReadingBar>();
    ui.set_state("idle".into());
    ui.set_mode("draft".into());
    ui.set_result_text("".into());
    ui.set_failure("".into());
    ui.set_detail("".into());
    ui.set_warning("".into());
    ui.set_unverified(ModelRc::default());
    ui.set_key_points(ModelRc::default());
    ui.set_next_action("".into());
}

fn close_bar(reader: &ReaderRef) {
    let key = reader.key();
    cancel_bar_work(key);
    update_bar(key, |bar| {
        bar.generation = next_generation();
        bar.request = None;
    });
    reset_bar_ui(reader);
}

fn bar_failed(reader: &ReaderRef, error: &CoreError) {
    let ui = reader.global::<AiReadingBar>();
    let (kind, detail) = match error {
        CoreError::AiNotConfigured => ("not-set-up", String::new()),
        other => failure(other),
    };
    ui.set_failure(kind.into());
    ui.set_detail(detail.into());
    ui.set_state("failed".into());
}

fn bar_waiting(key: ReaderKey, generation: u64) -> Option<ReaderRef> {
    (bar_of(key).generation == generation)
        .then(|| reader_of(key))
        .flatten()
}

fn insert_bar_draft(reader: &ReaderRef, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    crate::composer::compose_from_reader(reader.app(), reader, "reply", Some(text.to_owned()));
    reader.raise_main();
}

fn run_bar_draft(reader: &ReaderRef, instruction: String) {
    let key = reader.key();
    let bar = bar_of(key);
    let Some(thread_id) = bar.shown_thread else {
        return;
    };
    let message_id = i64::from(bar.shown_message_id);
    let sender_name = bar.sender_name.clone();
    let generation = next_generation();
    cancel_bar_work(key);
    update_bar(key, |bar| {
        bar.generation = generation;
        bar.request = Some(BarRequest::Draft {
            instruction: instruction.clone(),
        });
    });
    let ui = reader.global::<AiReadingBar>();
    ui.set_mode("draft".into());
    ui.set_state("working".into());
    ui.set_result_text("".into());
    ui.set_failure("".into());
    ENV.with_borrow(|env| {
        let Some(env) = env else { return };
        let Some(core) = core(&env.state) else { return };
        let weak = env.app.clone();
        let draft_live = Arc::new(std::sync::Mutex::new(String::new()));
        let draft_for_delta = Arc::clone(&draft_live);
        let weak_delta = weak.clone();
        let handle = env.runtime.spawn({
            let instruction = instruction.clone();
            async move {
                let reply_to = Some(message_id);
                let result = core
                    .ai_draft_stream(
                        Some(thread_id),
                        reply_to,
                        instruction,
                        sender_name,
                        None,
                        false,
                        move |delta| {
                            let partial = {
                                let mut draft = draft_for_delta.lock().expect("ai draft buffer");
                                draft.push_str(delta);
                                draft.clone()
                            };
                            let _ = weak_delta.upgrade_in_event_loop(move |_| {
                                let Some(reader) = bar_waiting(key, generation) else {
                                    return;
                                };
                                reader
                                    .global::<AiReadingBar>()
                                    .set_result_text(partial.into());
                            });
                        },
                    )
                    .await;
                let _ = weak.upgrade_in_event_loop(move |_| {
                    let Some(reader) = bar_waiting(key, generation) else {
                        return;
                    };
                    update_bar(key, |bar| bar.abort = None);
                    let ui = reader.global::<AiReadingBar>();
                    match result {
                        Ok(text) => {
                            let trimmed = text.trim();
                            if trimmed.is_empty() {
                                bar_failed(&reader, &CoreError::Other("empty ai draft".into()));
                            } else {
                                ui.set_result_text(trimmed.into());
                                ui.set_state("result".into());
                            }
                        }
                        Err(error) => bar_failed(&reader, &error),
                    }
                });
            }
        });
        update_bar(key, |bar| bar.abort = Some(handle.abort_handle()));
    });
}

fn run_bar_summarize(reader: &ReaderRef) {
    let key = reader.key();
    let Some(thread_id) = bar_of(key).shown_thread else {
        return;
    };
    let generation = next_generation();
    cancel_bar_work(key);
    update_bar(key, |bar| {
        bar.generation = generation;
        bar.request = Some(BarRequest::Summarize);
    });
    let ui = reader.global::<AiReadingBar>();
    ui.set_mode("summary".into());
    ui.set_state("working".into());
    ui.set_result_text("".into());
    with_core(
        move |core| Box::pin(async move { core.ai_summarize(thread_id).await }),
        move |_, result| {
            let Some(reader) = bar_waiting(key, generation) else {
                return;
            };
            update_bar(key, |bar| bar.abort = None);
            let ui = reader.global::<AiReadingBar>();
            match result {
                Ok(summary) => {
                    ui.set_key_points(strings(&summary.key_points));
                    ui.set_next_action(summary.next_action.clone().unwrap_or_default().into());
                    ui.set_warning(summary.warning.unwrap_or_default().into());
                    ui.set_unverified(strings(&summary.unverified));
                    let mut body = summary
                        .key_points
                        .iter()
                        .map(|point| format!("• {point}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if let Some(next) = summary.next_action.filter(|line| !line.trim().is_empty()) {
                        if !body.is_empty() {
                            body.push_str("\n\n");
                        }
                        body.push_str("Next: ");
                        body.push_str(&next);
                    }
                    ui.set_result_text(body.into());
                    ui.set_state("result".into());
                }
                Err(error) => bar_failed(&reader, &error),
            }
        },
    );
}

fn run_bar_rewrite(reader: &ReaderRef, instruction: String) {
    let key = reader.key();
    let text = reader.global::<AiReadingBar>().get_result_text().to_string();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let generation = next_generation();
    cancel_bar_work(key);
    update_bar(key, |bar| {
        bar.generation = generation;
        bar.request = Some(BarRequest::Rewrite {
            instruction: instruction.clone(),
        });
    });
    let ui = reader.global::<AiReadingBar>();
    ui.set_mode("draft".into());
    ui.set_state("working".into());
    ENV.with_borrow(|env| {
        let Some(env) = env else { return };
        let Some(core) = core(&env.state) else { return };
        let weak = env.app.clone();
        let live = Arc::new(std::sync::Mutex::new(String::new()));
        let live_delta = Arc::clone(&live);
        let weak_delta = weak.clone();
        let handle = env.runtime.spawn({
            let instruction = instruction.clone();
            let trimmed = trimmed.to_owned();
            async move {
                let result = core
                    .ai_rewrite_stream(trimmed, instruction, move |delta| {
                        let partial = {
                            let mut text = live_delta.lock().expect("ai rewrite buffer");
                            text.push_str(delta);
                            text.clone()
                        };
                        let _ = weak_delta.upgrade_in_event_loop(move |_| {
                            let Some(reader) = bar_waiting(key, generation) else {
                                return;
                            };
                            reader
                                .global::<AiReadingBar>()
                                .set_result_text(partial.into());
                        });
                    })
                    .await;
                let _ = weak.upgrade_in_event_loop(move |_| {
                    let Some(reader) = bar_waiting(key, generation) else {
                        return;
                    };
                    update_bar(key, |bar| bar.abort = None);
                    let ui = reader.global::<AiReadingBar>();
                    match result {
                        Ok(text) => {
                            let trimmed = text.trim();
                            if trimmed.is_empty() {
                                bar_failed(&reader, &CoreError::Other("empty ai draft".into()));
                            } else {
                                ui.set_result_text(trimmed.into());
                                ui.set_state("result".into());
                            }
                        }
                        Err(error) => bar_failed(&reader, &error),
                    }
                });
            }
        });
        update_bar(key, |bar| bar.abort = Some(handle.abort_handle()));
    });
}

fn run_bar_instruction(reader: &ReaderRef) {
    let instruction = reader.global::<AiReadingBar>().get_instruction().trim().to_owned();
    if instruction.is_empty() {
        return;
    }
    run_bar_draft(reader, instruction);
}

fn bar_chip(reader: &ReaderRef, index: i32) {
    let Some(instruction) = bar_instruction(index) else {
        return;
    };
    if reader.global::<AiReadingBar>().get_state() == "result" {
        run_bar_rewrite(reader, instruction);
    }
}

fn bar_retry(reader: &ReaderRef) {
    match bar_of(reader.key()).request.clone() {
        Some(BarRequest::Draft { instruction }) => run_bar_draft(reader, instruction),
        Some(BarRequest::Summarize) => run_bar_summarize(reader),
        Some(BarRequest::Rewrite { instruction }) => run_bar_rewrite(reader, instruction),
        None => {}
    }
}

fn bar_cancel(reader: &ReaderRef) {
    close_bar(reader);
}

fn attach_reading_bar(reader: &ReaderRef) {
    sync_bar_ready(reader);
    let bar = reader.global::<AiReadingBar>();
    let host = reader.host();
    bar.on_draft_reply(move || {
        if let Some(reader) = host.upgrade() {
            run_bar_draft(&reader, flectar_mail_core::ai::DRAFT_REPLY.to_owned());
        }
    });
    let host = reader.host();
    bar.on_summarize(move || {
        if let Some(reader) = host.upgrade() {
            run_bar_summarize(&reader);
        }
    });
    let host = reader.host();
    bar.on_run_instruction(move || {
        if let Some(reader) = host.upgrade() {
            run_bar_instruction(&reader);
        }
    });
    let host = reader.host();
    bar.on_chip(move |index| {
        if let Some(reader) = host.upgrade() {
            bar_chip(&reader, index);
        }
    });
    let host = reader.host();
    bar.on_cancel(move || {
        if let Some(reader) = host.upgrade() {
            bar_cancel(&reader);
        }
    });
    let host = reader.host();
    bar.on_regenerate(move || {
        if let Some(reader) = host.upgrade() {
            bar_retry(&reader);
        }
    });
    let host = reader.host();
    bar.on_discard(move || {
        if let Some(reader) = host.upgrade() {
            bar_cancel(&reader);
        }
    });
    let host = reader.host();
    bar.on_insert_reply(move || {
        if let Some(reader) = host.upgrade() {
            insert_bar_draft(&reader, &reader.global::<AiReadingBar>().get_result_text());
        }
    });
    let host = reader.host();
    bar.on_open_composer(move || {
        if let Some(reader) = host.upgrade() {
            insert_bar_draft(&reader, &reader.global::<AiReadingBar>().get_result_text());
        }
    });
    let host = reader.host();
    bar.on_retry(move || {
        if let Some(reader) = host.upgrade() {
            bar_retry(&reader);
        }
    });
    let host = reader.host();
    bar.on_open_settings(move || {
        if let Some(reader) = host.upgrade() {
            open_settings(reader.app());
            reader.raise_main();
        }
    });
}

// ---- The card above the conversation ---------------------------------------

/// The reader shows `message`: a card for another conversation goes.
pub(super) fn project(reader: &ReaderRef, message: &MailMessage) {
    let shown = message.thread_id.unwrap_or(-i64::from(message.id));
    let mut stale = false;
    update_card(reader.key(), |card| {
        card.shown_thread = message.thread_id;
        card.shown_key = Some(shown);
        stale = card.key.is_some_and(|key| key != shown);
    });
    let is_draft =
        message.folder == "Drafts" || message.send_at.is_some() || message.label == "DRAFT";
    let mut bar_stale = false;
    update_bar(reader.key(), |bar| {
        bar.shown_thread = message.thread_id;
        bar.shown_key = Some(shown);
        bar.shown_message_id = message.id;
        bar.sender_name = message.sender.clone();
        bar_stale = bar.request.is_some() && bar.shown_key != Some(shown);
    });
    reader.global::<AiReadingBar>().set_available(!is_draft);
    sync_bar_ready(reader);
    if bar_stale {
        close_bar(reader);
    }
    if stale {
        close_card(reader);
    }
}

/// No message is shown.
pub(super) fn clear(reader: &ReaderRef) {
    update_card(reader.key(), |card| {
        card.shown_thread = None;
        card.shown_key = None;
    });
    close_card(reader);
    update_bar(reader.key(), |bar| {
        bar.shown_thread = None;
        bar.shown_key = None;
    });
    reader.global::<AiReadingBar>().set_available(false);
    close_bar(reader);
}

/// A reader's window closed.
#[cfg(desktop)]
pub(super) fn forget(key: ReaderKey) {
    CARDS.with(|cards| cards.remove(key));
    cancel_bar_work(key);
    BARS.with(|bars| bars.remove(key));
}

fn close_card(reader: &ReaderRef) {
    update_card(reader.key(), |card| {
        card.generation = next_generation();
        card.key = None;
        card.request = None;
    });
    let ui = reader.global::<AiSummary>();
    ui.set_state("".into());
    ui.set_replies_state("".into());
    ui.set_replies(ModelRc::default());
}

fn card_failed(reader: &ReaderRef, error: &CoreError) {
    let ui = reader.global::<AiSummary>();
    let (kind, detail) = match error {
        CoreError::AiNotConfigured => ("not-set-up", String::new()),
        other => failure(other),
    };
    ui.set_failure(kind.into());
    ui.set_detail(detail.into());
}

/// The reader `key` while it still waits for the answer to `generation`.
fn waiting(key: ReaderKey, generation: u64) -> Option<ReaderRef> {
    (card(key).generation == generation)
        .then(|| reader_of(key))
        .flatten()
}

/// Asks the server for `request`, in the card, in place of what it showed.
fn ask_server(reader: &ReaderRef, request: Request) {
    let key = reader.key();
    let generation = next_generation();
    update_card(key, |card| {
        card.generation = generation;
        card.key = card.shown_key;
        card.request = Some(request.clone());
    });
    let ui = reader.global::<AiSummary>();
    ui.set_mode(match request {
        Request::Summary(_) => "summary".into(),
        Request::Answer { .. } => "answer".into(),
    });
    ui.set_state("summarizing".into());
    ui.set_replies_state("".into());
    ui.set_replies(ModelRc::default());
    ui.set_unverified(ModelRc::default());
    match request {
        Request::Summary(thread_id) => with_core(
            move |core| Box::pin(async move { core.ai_summarize(thread_id).await }),
            move |_, result| {
                let Some(reader) = waiting(key, generation) else {
                    return;
                };
                let ui = reader.global::<AiSummary>();
                match result {
                    Ok(summary) => {
                        ui.set_key_points(strings(&summary.key_points));
                        ui.set_next_action(summary.next_action.unwrap_or_default().into());
                        ui.set_warning(summary.warning.unwrap_or_default().into());
                        ui.set_unverified(strings(&summary.unverified));
                        ui.set_omitted(i32::try_from(summary.omitted).unwrap_or(i32::MAX));
                        ui.set_proposed_reply(summary.proposed_reply.unwrap_or_default().into());
                        ui.set_state("shown".into());
                    }
                    Err(error) => {
                        card_failed(&reader, &error);
                        ui.set_state("failed".into());
                    }
                }
            },
        ),
        Request::Answer { instruction, text } => with_core(
            move |core| Box::pin(async move { core.ai_answer(text, instruction).await }),
            move |_, result| {
                let Some(reader) = waiting(key, generation) else {
                    return;
                };
                let ui = reader.global::<AiSummary>();
                match result {
                    Ok(answer) => {
                        ui.set_answer(answer.text.into());
                        ui.set_unverified(strings(&answer.unverified));
                        ui.set_state("shown".into());
                    }
                    Err(error) => {
                        card_failed(&reader, &error);
                        ui.set_state("failed".into());
                    }
                }
            },
        ),
    }
}

fn summarize(reader: &ReaderRef) {
    if let Some(thread_id) = card(reader.key()).shown_thread {
        ask_server(reader, Request::Summary(thread_id));
    }
}

/// Runs Explain, -1, or the user's prompt `index` on `text` the user selected
/// in a message.
fn ask(reader: &ReaderRef, index: i32, text: &str) {
    let text = text.trim();
    let instruction = if index < 0 {
        Some(flectar_mail_core::ai::EXPLAIN.to_owned())
    } else {
        prompt(index)
    };
    if let Some(instruction) = instruction.filter(|_| !text.is_empty()) {
        let text = text.to_owned();
        ask_server(reader, Request::Answer { instruction, text });
    }
}

fn retry(reader: &ReaderRef) {
    if let Some(request) = card(reader.key()).request {
        ask_server(reader, request);
    }
}

fn suggest_replies(reader: &ReaderRef) {
    let key = reader.key();
    let card = card(key);
    let Some(Request::Summary(thread_id)) = card.request else {
        return;
    };
    let generation = card.generation;
    reader
        .global::<AiSummary>()
        .set_replies_state("loading".into());
    with_core(
        move |core| Box::pin(async move { core.ai_quick_replies(thread_id).await }),
        move |_, result| {
            let Some(reader) = waiting(key, generation) else {
                return;
            };
            let ui = reader.global::<AiSummary>();
            match result {
                Ok(replies) => {
                    ui.set_replies(strings(&replies));
                    ui.set_replies_state("shown".into());
                }
                Err(error) => {
                    card_failed(&reader, &error);
                    ui.set_replies_state("failed".into());
                }
            }
        },
    );
}

/// The card's actions in a reader, and the prompts its selection menu lists.
pub(super) fn attach(reader: &ReaderRef) {
    let card = reader.global::<AiSummary>();
    card.set_prompts(prompt_names());
    let host = reader.host();
    card.on_summarize(move || {
        if let Some(reader) = host.upgrade() {
            summarize(&reader);
        }
    });
    let host = reader.host();
    card.on_ask(move |index, text| {
        if let Some(reader) = host.upgrade() {
            ask(&reader, index, &text);
        }
    });
    let host = reader.host();
    card.on_retry(move || {
        if let Some(reader) = host.upgrade() {
            retry(&reader);
        }
    });
    let host = reader.host();
    card.on_close(move || {
        if let Some(reader) = host.upgrade() {
            close_card(&reader);
        }
    });
    let host = reader.host();
    card.on_suggest_replies(move || {
        if let Some(reader) = host.upgrade() {
            suggest_replies(&reader);
        }
    });
    let host = reader.host();
    card.on_open_settings(move || {
        if let Some(reader) = host.upgrade() {
            open_settings(reader.app());
            reader.raise_main();
        }
    });
    attach_reading_bar(reader);
}

// ---- Settings → AI ---------------------------------------------------------

/// Settings and the reader show what the core has.
fn project_settings(app: &AppWindow, settings: &AiSettings, key_saved: bool) {
    let ui = app.global::<Ai>();
    ui.set_url(settings.url.as_str().into());
    ui.set_model(settings.model.as_str().into());
    ui.set_ready(settings.ready());
    ui.set_key_saved(key_saved);
}

fn project_prompts(app: &AppWindow, prompts: &[AiPrompt]) {
    let rows: Vec<AiPromptRow> = prompts
        .iter()
        .map(|prompt| AiPromptRow {
            name: prompt.name.as_str().into(),
            instruction: prompt.instruction.as_str().into(),
        })
        .collect();
    app.global::<Ai>()
        .set_prompts(ModelRc::new(VecModel::from(rows)));
    SHOWN_PROMPTS.set(Some(prompts.to_vec()));
}

/// The saved settings changed: the reader's and composers' menus follow.
fn settings_changed(app: &AppWindow, settings: AiSettings) {
    SETTINGS.set(settings);
    crate::reader_host::for_each_reader(app, |reader| {
        reader.global::<AiSummary>().set_prompts(prompt_names());
        sync_bar_ready(&reader);
    });
    crate::composer::services_changed();
}

/// Settings lists the models of the server at `url` in place of the model's
/// name, with the one chosen, else the first. False when the chosen one isn't
/// there.
fn show_models(app: &AppWindow, url: String, models: Vec<String>) -> bool {
    let ui = app.global::<Ai>();
    let current = ui.get_model().to_string();
    let found = models.iter().position(|model| *model == current);
    ui.set_models(strings(&models));
    ui.set_model_index(
        found
            .and_then(|index| i32::try_from(index).ok())
            .unwrap_or(0),
    );
    if found.is_none()
        && let Some(first) = models.first()
    {
        ui.set_model(first.as_str().into());
    }
    MODELS.set((url, models));
    found.is_some()
}

fn refresh() {
    with_core(
        |core| {
            Box::pin(async move {
                let settings = core.ai_settings().await;
                let status = core.ai_status().await;
                (settings, status)
            })
        },
        |app, (settings, status)| {
            let (Ok(settings), Ok(status)) = (settings, status) else {
                return;
            };
            project_settings(app, &settings, status.key_saved);
            // The models listed stay for the server saved, and go with
            // another.
            let (url, models) = MODELS.take();
            if url == settings.url && !models.is_empty() {
                show_models(app, url, models);
            } else {
                app.global::<Ai>().set_models(ModelRc::default());
            }
            if SHOWN_PROMPTS.with_borrow(|shown| shown.as_ref() != Some(&settings.prompts)) {
                project_prompts(app, &settings.prompts);
            }
            settings_changed(app, settings);
        },
    );
}

/// The core is ready: the settings come in, so the composer and translation
/// know whether a server is set up, without asking the server anything.
pub(super) fn core_ready() {
    refresh();
}

fn save(app: &AppWindow, key: String) {
    let ui = app.global::<Ai>();
    let mut settings = SETTINGS.with_borrow(Clone::clone);
    settings.url = ui.get_url().trim().to_owned();
    settings.model = ui.get_model().trim().to_owned();
    ui.set_state("checking".into());
    let url = settings.url.clone();
    let saved_url = url.clone();
    let model = settings.model.clone();
    with_core(
        move |core| {
            Box::pin(async move {
                core.set_ai_settings(settings).await?;
                if !key.trim().is_empty() {
                    core.set_ai_key(key).await?;
                }
                core.ai_list_models(url).await
            })
        },
        move |app, result: Result<Vec<String>, CoreError>| {
            let ui = app.global::<Ai>();
            match result {
                // A server that lists models has to have the one saved.
                Ok(models) => {
                    let listed = !models.is_empty();
                    if show_models(app, saved_url, models) || !listed {
                        ui.set_state("ready".into());
                    } else {
                        ui.set_state("failed".into());
                        ui.set_failure("missing".into());
                        ui.set_detail(model.into());
                    }
                }
                Err(error) => {
                    let (kind, detail) = failure(&error);
                    ui.set_state("failed".into());
                    ui.set_failure(kind.into());
                    ui.set_detail(detail.into());
                }
            }
            refresh();
        },
    );
}

fn list_models(app: &AppWindow) {
    let ui = app.global::<Ai>();
    let url = ui.get_url().trim().to_owned();
    let listed_url = url.clone();
    ui.set_state("checking".into());
    with_core(
        move |core| Box::pin(async move { core.ai_list_models(url).await }),
        move |app, result: Result<Vec<String>, CoreError>| {
            let ui = app.global::<Ai>();
            match result {
                Ok(models) => {
                    ui.set_state("".into());
                    show_models(app, listed_url, models);
                }
                Err(error) => {
                    let (kind, detail) = failure(&error);
                    ui.set_state("failed".into());
                    ui.set_failure(kind.into());
                    ui.set_detail(detail.into());
                }
            }
        },
    );
}

fn remove_key() {
    with_core(
        |core| Box::pin(async move { core.set_ai_key(String::new()).await }),
        |app, result: Result<(), CoreError>| {
            if let Err(error) = result {
                crate::undo::tell(
                    app,
                    UiMessage::detail("Could not remove the key: {}", error),
                );
            }
            app.global::<Ai>().set_state("".into());
            refresh();
        },
    );
}

/// The prompt rows as Settings shows them, with `change` made to them.
fn edit_prompts(app: &AppWindow, change: impl FnOnce(&mut Vec<AiPromptRow>)) {
    let ui = app.global::<Ai>();
    let mut rows: Vec<AiPromptRow> = ui.get_prompts().iter().collect();
    change(&mut rows);
    ui.set_prompts(ModelRc::new(VecModel::from(rows)));
    ui.set_prompts_state("".into());
}

fn save_prompts(app: &AppWindow) {
    let mut settings = SETTINGS.with_borrow(Clone::clone);
    settings.prompts = app
        .global::<Ai>()
        .get_prompts()
        .iter()
        .map(|row| AiPrompt {
            name: row.name.trim().to_owned(),
            instruction: row.instruction.trim().to_owned(),
        })
        .collect();
    with_core(
        move |core| {
            Box::pin(async move {
                core.set_ai_settings(settings).await?;
                core.ai_settings().await
            })
        },
        |app, result: Result<AiSettings, CoreError>| match result {
            Ok(saved) => {
                project_prompts(app, &saved.prompts);
                settings_changed(app, saved);
                app.global::<Ai>().set_prompts_state("saved".into());
            }
            Err(error) => crate::undo::tell(
                app,
                UiMessage::detail("Could not save the prompts: {}", error),
            ),
        },
    );
}

pub(super) fn install(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Handle,
) {
    ENV.set(Some(Env {
        app: app.as_weak(),
        state: Rc::clone(state),
        runtime: runtime.clone(),
    }));
    let ui = app.global::<Ai>();
    ui.on_refresh(refresh);
    let weak = app.as_weak();
    ui.on_save(move |key| {
        if let Some(app) = weak.upgrade() {
            save(&app, key.to_string());
        }
    });
    ui.on_remove_key(remove_key);
    let weak = app.as_weak();
    ui.on_list_models(move || {
        if let Some(app) = weak.upgrade() {
            list_models(&app);
        }
    });
    let weak = app.as_weak();
    ui.on_model_chosen(move |index| {
        let Some(app) = weak.upgrade() else { return };
        let model = MODELS.with_borrow(|(_, models)| {
            usize::try_from(index)
                .ok()
                .and_then(|index| models.get(index).cloned())
        });
        if let Some(model) = model {
            app.global::<Ai>().set_model(model.into());
        }
    });
    let weak = app.as_weak();
    ui.on_add_prompt(move || {
        if let Some(app) = weak.upgrade() {
            edit_prompts(&app, |rows| rows.push(AiPromptRow::default()));
        }
    });
    let weak = app.as_weak();
    ui.on_remove_prompt(move |index| {
        let Some(app) = weak.upgrade() else { return };
        edit_prompts(&app, |rows| {
            if let Ok(index) = usize::try_from(index)
                && index < rows.len()
            {
                rows.remove(index);
            }
        });
    });
    let weak = app.as_weak();
    ui.on_save_prompts(move || {
        if let Some(app) = weak.upgrade() {
            save_prompts(&app);
        }
    });

    attach(&ReaderRef::main(app));
}

#[cfg(test)]
mod tests {
    use super::*;
    use flectar_mail_core::ai;

    #[test]
    fn writing_instructions_cover_builtin_chips() {
        assert_eq!(
            instruction(-1).as_deref(),
            Some(ai::PROOFREAD)
        );
        assert_eq!(instruction(-2).as_deref(), Some(ai::SHORTER));
        assert_eq!(instruction(-5).as_deref(), Some(ai::FRIENDLIER));
    }

    #[test]
    fn user_prompts_still_start_at_zero() {
        SETTINGS.with_borrow_mut(|settings| {
            settings.prompts = vec![AiPrompt {
                name: "Tone".into(),
                instruction: "Keep it casual.".into(),
            }];
        });
        assert_eq!(instruction(0).as_deref(), Some("Keep it casual."));
        SETTINGS.with_borrow_mut(|settings| settings.prompts.clear());
    }
}
