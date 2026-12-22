//! Notes page, the Meeting notes add-on's: one click records a meeting locally,
//! Whisper transcribes it locally, and Codex writes the report on this laptop.
//!
//! - Before a meeting: a neutral notes badge beside the record button, what
//!   it hears (the microphone and the PC's own sound: a call in Meet, Zoom or
//!   Teams, with no bot joining it), and the notes saved last with Open.
//! - Listening: the time, a bar for each source, and Stop.
//! - After Stop: local transcription, then a structured report.
//! - The notes: the title, the summary's first lines, how many action
//!   items, and Open, Copy, the folder and a new meeting.
//! - What went wrong, in plain words, with Try again while the recording
//!   is kept.
//!
//! The page only draws and asks (`Command::Notes`); the app runs the
//! recording and the handing over (`services::notes`). It updates while a
//! meeting is recorded or written up, and rests otherwise.

use crate::commands::{Command, NotesCmd};
use crate::gfx::{TextStyle, Weight};
use crate::icons::Icon;
use crate::state::AppState;
use crate::ui::{wid, PillStyle, Ui, PILL_GAP, PILL_SMALL};
use poni_core::geom::{palette, Color, Point, Rect};
use poni_core::notes::{fmt_length, CaptureIssue, Phase, Problem};

/// Every state is this tall, so the island never jumps between them.
const HEIGHT: f32 = 180.0;
/// The notes badge's column, and the gap to the right one.
const LEFT_W: f32 = 150.0;
const COL_GAP: f32 = 18.0;
const BADGE_W: f32 = 84.0;
const BADGE_Y: f32 = 46.0;
const BUTTON_R: f32 = 24.0;
const BUTTON_Y: f32 = 124.0;
/// The level bars' row spacing.
const BAR_H: f32 = 6.0;
const METER_ROW: f32 = 26.0;
/// A neutral notes accent, separate from the app's mascot branding.
const ACCENT: Color = palette::BLUE;
const REC: Color = palette::RED;
const MIC_SETTINGS: &str =
    if cfg!(target_os = "macos") { "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone" } else { "ms-settings:privacy-microphone" };
/// What the computer's own sound is called on this one.
const OWN_SOUND: &str = if cfg!(target_os = "macos") { "the Mac's sound" } else { "the PC's sound" };

pub fn height(_st: &AppState) -> f32 { HEIGHT }

/// The time under the notes badge moves on each second while recording.
pub fn next_wake(st: &AppState) -> Option<f64> {
    st.notes.next_second(st.now).map(|b| st.now + b)
}

pub fn draw(ui: &mut Ui, st: &mut AppState, area: Rect) {
    // Fixed layout height: the island's spring may still be opening.
    let area = Rect::new(area.x, area.y, area.w, HEIGHT);
    let left = Rect::new(area.x, area.y, LEFT_W, area.h);
    let right = Rect::new(area.x + LEFT_W + COL_GAP, area.y, (area.w - LEFT_W - COL_GAP).max(0.0), area.h);
    let phase = st.notes.phase.clone();
    let badge_at = Point::new(left.center().x, left.y + BADGE_Y);
    ui.c.fill_rrect(Rect::from_center(badge_at, BADGE_W, BADGE_W), 20.0, ACCENT.with_alpha(0.16));
    ui.c.icon(Icon::Notes, Rect::from_center(badge_at, 42.0, 42.0), ACCENT);
    draw_button(ui, st, &phase, Point::new(left.center().x, left.y + BUTTON_Y));
    match phase {
        Phase::Idle => draw_idle(ui, st, right),
        Phase::Listening { .. } => draw_listening(ui, st, right),
        Phase::Sending { sent, parts } => draw_sending(ui, right, sent, parts),
        Phase::Writing { since } => draw_writing(ui, st, right, since),
        Phase::Ready => draw_ready(ui, st, right),
        Phase::Failed(p) => draw_failed(ui, st, right, p),
    }
}

/// The round button under the notes badge: record (Take notes), Stop while listening,
/// faint while the notes are on their way. Its line under it.
fn draw_button(ui: &mut Ui, st: &mut AppState, phase: &Phase, c: Point) {
    let listening = matches!(phase, Phase::Listening { .. });
    // A kept recording waits for Try again or Throw away before a new one.
    let busy = matches!(phase, Phase::Sending { .. } | Phase::Writing { .. }) || (matches!(phase, Phase::Failed(_)) && st.ui.notes_kept);
    let r = Rect::from_center(c, 2.0 * BUTTON_R, 2.0 * BUTTON_R);
    let resp = if busy { Default::default() } else { ui.button(wid("notes.button"), r) };
    let lift = |col: Color| if resp.pressed { Color::lerp(col, Color::white(1.0), 0.2) } else if resp.hovered { Color::lerp(col, Color::white(1.0), 0.1) } else { col };
    let under = Rect::new(c.x - 70.0, c.y + BUTTON_R + 8.0, 140.0, 18.0);
    if listening {
        let level = st.notes.mic.max(st.notes.pc).clamp(0.0, 1.0);
        ui.c.fill_circle(c, BUTTON_R + 4.0 + 10.0 * level, REC.with_alpha(0.22));
        ui.c.fill_circle(c, BUTTON_R, lift(REC));
        ui.c.icon(Icon::Stop, Rect::from_center(c, 20.0, 20.0), palette::ON_ACCENT);
        let t = fmt_length(st.notes.elapsed(st.now));
        ui.c.text(&t, under, &TextStyle::body().weight(Weight::Semibold).tabular().center().color(REC));
        if resp.clicked {
            st.cmd(Command::Notes(NotesCmd::Stop));
        }
        return;
    }
    let fill = if busy { palette::SURFACE } else { REC };
    ui.c.fill_circle(c, BUTTON_R, lift(fill));
    ui.c.fill_circle(c, 8.0, if busy { palette::TEXT_FAINT } else { palette::ON_ACCENT });
    let line = match phase {
        Phase::Sending { .. } | Phase::Writing { .. } => "Taking notes\u{2026}",
        _ if busy => "Recording kept",
        _ => "Take notes",
    };
    ui.c.text(line, under, &TextStyle::footnote().weight(Weight::Semibold).center().color(if busy { palette::TEXT_FAINT } else { palette::TEXT }));
    if resp.clicked {
        st.cmd(Command::Notes(NotesCmd::Start));
    }
}

fn headline(ui: &mut Ui, r: Rect, text: &str) -> f32 {
    let st = TextStyle::headline().wrap().top();
    let (_, h) = ui.c.measure(text, &st, r.w);
    ui.c.text(text, Rect::new(r.x, r.y, r.w, h + 1.0), &st);
    r.y + h
}

fn para(ui: &mut Ui, r: Rect, text: &str, color: Color) -> f32 {
    let st = TextStyle::footnote().color(color).wrap().top();
    let (_, h) = ui.c.measure(text, &st, r.w);
    ui.c.text(text, Rect::new(r.x, r.y, r.w, h + 1.0), &st);
    r.y + h
}

/// Capsules left to right from (`x`, `y`): each one's click, in order.
fn buttons(ui: &mut Ui, x: f32, y: f32, list: &[(&str, &str, Option<Icon>, PillStyle)]) -> Vec<bool> {
    let mut x = x;
    list.iter()
        .map(|(id, label, icon, style)| {
            let w = ui.pill_width(label, icon.is_some(), true);
            let clicked = ui.pill(wid(id), Rect::new(x, y, w, PILL_SMALL), label, *icon, *style).clicked;
            x += w + PILL_GAP;
            clicked
        })
        .collect()
}

fn draw_idle(ui: &mut Ui, st: &mut AppState, r: Rect) {
    let r = Rect::new(r.x, r.y + 4.0, r.w.min(420.0), r.h);
    let y = headline(ui, r, "Meeting notes");
    let body = if cfg!(target_os = "macos") {
        "Record your microphone and your Mac's sound so calls in Meet, Zoom or Teams are heard without a bot. Whisper transcribes locally; ChatGPT writes the Indonesian report to Documents \u{203a} Meeting Notes."
    } else {
        "Record your microphone and your PC's sound so calls in Meet, Zoom or Teams are heard without a bot. Whisper transcribes locally; ChatGPT writes the Indonesian report to Documents \u{203a} Meeting Notes."
    };
    let y = para(ui, Rect::new(r.x, y + 6.0, r.w, 64.0), body, palette::TEXT_DIM);
    let (label, icon, style, hint, command) = match (st.ui.notes_codex_ready, st.ui.notes_codex_waiting) {
        (Some(true), _) => ("ChatGPT active", Some(Icon::Check), PillStyle::Primary(palette::GREEN), "Ready to write meeting reports.", None),
        (_, true) => ("Signing in…", Some(Icon::Open), PillStyle::Primary(ACCENT), "Finish sign-in in the browser, then return here.", None),
        (Some(false), _) => ("Sign in to Codex", Some(Icon::Open), PillStyle::Primary(ACCENT), "Codex uses a browser sign-in; ChatGPT Desktop sign-in is separate.", Some(NotesCmd::SignInCodex)),
        (None, _) => ("Check sign-in", Some(Icon::Open), PillStyle::Primary(ACCENT), "After signing in, check the Codex CLI session here.", Some(NotesCmd::CheckCodex)),
    };
    let action_w = ui.pill_width(label, icon.is_some(), true);
    if ui.pill(wid("notes.codex"), Rect::new(r.x, y + 8.0, action_w, PILL_SMALL), label, icon, style).clicked {
        if let Some(command) = command {
            st.cmd(Command::Notes(command));
        }
    }
    ui.c.text(hint, Rect::new(r.x + action_w + 10.0, y + 8.0, (r.w - action_w - 10.0).max(0.0), 30.0), &TextStyle::caption().color(palette::TEXT_FAINT).wrap().top());
    let y = y + 8.0 + PILL_SMALL;
    let language_y = y + 4.0;
    ui.c.text("Transcript:", Rect::new(r.x, language_y + 6.0, 68.0, 16.0), &TextStyle::caption().color(palette::TEXT_DIM));
    let choices = [(poni_core::notes::Lang::Auto, "Auto"), (poni_core::notes::Lang::Id, "Indonesian"), (poni_core::notes::Lang::En, "English")];
    let mut language_x = r.x + 72.0;
    for (lang, label) in choices {
        let width = ui.pill_width(label, false, true);
        let selected = st.settings.notes_lang == lang;
        if ui.pill(wid(match lang {
            poni_core::notes::Lang::Auto => "notes.lang.auto",
            poni_core::notes::Lang::Id => "notes.lang.id",
            poni_core::notes::Lang::En => "notes.lang.en",
        }), Rect::new(language_x, language_y, width, PILL_SMALL), label, None, if selected { PillStyle::Primary(ACCENT) } else { PillStyle::Utility }).clicked {
            st.cmd(Command::Notes(NotesCmd::SetTranscriptLang(lang)));
        }
        language_x += width + PILL_GAP;
    }
    let foot = Rect::new(r.x, r.bottom() - PILL_SMALL - 6.0, r.w, PILL_SMALL);
    // Only what the line shows: a meeting's transcript can run to thousands of lines.
    let last = st.notes.last.as_ref().map(|l| (l.notes.title.clone(), l.notes.secs));
    match last {
        Some((title, secs)) => {
            let line = format!("Last: {title} \u{b7} {} min", (secs as f32 / 60.0).round().max(1.0));
            let w = ui.pill_width("Open", true, true);
            ui.c.text(&line, Rect::new(foot.x, foot.y, foot.w - w - 10.0, foot.h), &TextStyle::footnote().color(palette::TEXT_DIM));
            if ui.pill(wid("notes.open-last"), Rect::new(foot.right() - w, foot.y, w, PILL_SMALL), "Open", Some(Icon::Open), PillStyle::Utility).clicked {
                st.cmd(Command::Notes(NotesCmd::Open));
            }
        }
        None => {
            // The preference row above keeps the idle state useful without a previous report.
        }
    }
}

fn draw_listening(ui: &mut Ui, st: &mut AppState, r: Rect) {
    let r = Rect::new(r.x, r.y + 4.0, r.w.min(420.0), r.h);
    let y = headline(ui, r, "Recording meeting");
    let y = para(ui, Rect::new(r.x, y + 4.0, r.w, 40.0), "The recording stays on this laptop. Stop when the meeting ends.", palette::TEXT_DIM) + 14.0;
    let row = METER_ROW;
    let rows = [
        ("You", "microphone", Icon::Mic, st.notes.mic_on, st.notes.mic, st.ui.notes_mic_muted, NotesCmd::ToggleMicMute, "notes.mute-you"),
        ("The call", OWN_SOUND, if st.ui.notes_pc_muted { Icon::VolumeMute } else { Icon::Volume }, st.notes.pc_on, st.notes.pc, st.ui.notes_pc_muted, NotesCmd::TogglePcMute, "notes.mute-call"),
    ];
    for (i, (name, source, icon, on, level, muted, command, id)) in rows.into_iter().enumerate() {
        let ry = y + i as f32 * row;
        let label = TextStyle::footnote().weight(Weight::Semibold);
        ui.c.text(name, Rect::new(r.x, ry, 70.0, 16.0), &label);
        let toggle = if muted { "Unmute" } else { "Mute" };
        let toggle_w = ui.pill_width(toggle, true, true);
        let toggle_x = r.right() - toggle_w;
        let bar = Rect::new(r.x + 74.0, ry + 5.0, (toggle_x - r.x - 82.0).max(0.0), BAR_H);
        if on && !muted {
            ui.c.fill_rrect(bar, BAR_H / 2.0, palette::SURFACE);
            // A square-root scale, so quiet speech still moves the bar.
            let w = (bar.w * level.clamp(0.0, 1.0).sqrt()).max(BAR_H);
            ui.c.fill_rrect(Rect::new(bar.x, bar.y, w, bar.h), BAR_H / 2.0, ACCENT);
        } else if muted {
            ui.c.text("Muted", Rect::new(bar.x, ry, bar.w, 16.0), &TextStyle::caption().color(palette::TEXT_FAINT));
        } else {
            let off = format!("No {source}");
            ui.c.text(&off, Rect::new(bar.x, ry, bar.w, 16.0), &TextStyle::footnote().color(palette::TEXT_FAINT));
        }
        if ui.pill(wid(id), Rect::new(toggle_x, ry - 5.0, toggle_w, PILL_SMALL), toggle, Some(icon), if muted { PillStyle::Primary(ACCENT) } else { PillStyle::Utility }).clicked {
            st.cmd(Command::Notes(command));
        }
    }
    let foot = y + 2.0 * row + 6.0;
    para(ui, Rect::new(r.x, foot, r.w, 30.0), "No words leave the laptop while you record.", palette::TEXT_FAINT);
    // The bars follow the voices.
    ui.request_live();
}

fn draw_sending(ui: &mut Ui, r: Rect, sent: u32, parts: u32) {
    let r = Rect::new(r.x, r.y + 4.0, r.w.min(420.0), r.h);
    let y = headline(ui, r, "Preparing local transcription");
    let line = if parts > 1 { format!("Part {} of {parts}", (sent + 1).min(parts)) } else { "One part".to_string() };
    let y = para(ui, Rect::new(r.x, y + 4.0, r.w, 20.0), &line, palette::TEXT_DIM) + 12.0;
    let bar = Rect::new(r.x, y, r.w, BAR_H);
    ui.c.fill_rrect(bar, BAR_H / 2.0, palette::SURFACE);
    let done = if parts == 0 { 0.0 } else { sent as f32 / parts as f32 };
    ui.c.fill_rrect(Rect::new(bar.x, bar.y, (bar.w * done).max(BAR_H), bar.h), BAR_H / 2.0, ACCENT);
    para(ui, Rect::new(r.x, y + 20.0, r.w, 40.0), "Audio stays local. After transcription, ChatGPT creates the report.", palette::TEXT_FAINT);
}

fn draw_writing(ui: &mut Ui, st: &AppState, r: Rect, since: f64) {
    let r = Rect::new(r.x, r.y + 4.0, r.w.min(420.0), r.h);
    let y = headline(ui, r, "ChatGPT is writing your report\u{2026}");
    let mins = (st.notes.secs / 1200.0).ceil().max(1.0) as u32;
    let line = format!("{} so far \u{b7} usually about {mins} min for a meeting this long", fmt_length(st.now - since));
    let y = para(ui, Rect::new(r.x, y + 4.0, r.w, 36.0), &line, palette::TEXT_DIM);
    para(ui, Rect::new(r.x, y + 12.0, r.w, 40.0), "The transcript and report are kept on this laptop.", palette::TEXT_FAINT);
}

fn draw_ready(ui: &mut Ui, st: &mut AppState, r: Rect) {
    // Only what the page shows: a meeting's transcript can run to thousands of lines.
    let Some((title, secs, s, actions, summary)) = st.notes.last.as_ref().map(|l| (l.notes.title.clone(), l.notes.secs, l.started, l.notes.actions.len(), l.notes.summary.iter().take(6).cloned().collect::<Vec<_>>())) else {
        return;
    };
    let r = Rect::new(r.x, r.y + 2.0, r.w.min(440.0), r.h);
    let title_st = TextStyle::headline();
    ui.c.text(&title, Rect::new(r.x, r.y, r.w, 20.0), &title_st);
    let when = format!("{:02}:{:02} \u{b7} {} min \u{b7} {actions} action item{}", s.hour, s.minute, (secs as f32 / 60.0).round().max(1.0), if actions == 1 { "" } else { "s" });
    ui.c.text(&when, Rect::new(r.x, r.y + 22.0, r.w, 15.0), &TextStyle::caption().color(palette::TEXT_DIM));
    // The summary's first lines, as many as fit above the buttons.
    let buttons_y = r.bottom() - PILL_SMALL - 6.0;
    let mut y = r.y + 44.0;
    let body = TextStyle::footnote().wrap().top();
    ui.c.clip(Rect::new(r.x, y, r.w, buttons_y - 8.0 - y));
    for line in &summary {
        let text = format!("\u{2022}  {line}");
        let (_, h) = ui.c.measure(&text, &body, r.w);
        if y + h > buttons_y - 8.0 {
            break;
        }
        ui.c.text(&text, Rect::new(r.x, y, r.w, h + 1.0), &body);
        y += h + 3.0;
    }
    ui.c.unclip();
    let clicks = buttons(
        ui,
        r.x,
        buttons_y,
        &[
            ("notes.open", "Open notes", Some(Icon::Open), PillStyle::Primary(ACCENT)),
            ("notes.copy", "Copy", Some(Icon::Copy), PillStyle::Neutral),
            ("notes.folder", "", Some(Icon::Folder), PillStyle::Utility),
            ("notes.done", "Done", None, PillStyle::Utility),
        ],
    );
    for (clicked, cmd) in clicks.into_iter().zip([NotesCmd::Open, NotesCmd::Copy, NotesCmd::Folder, NotesCmd::Done]) {
        if clicked {
            st.cmd(Command::Notes(cmd));
        }
    }
    if let Some((text, until)) = st.ui.notes_note.clone() {
        if ui.now < until {
            let w = ui.c.measure(&text, &TextStyle::caption(), 200.0).0 + 2.0;
            ui.c.text(&text, Rect::new(r.right() - w, r.y + 22.0, w, 15.0), &TextStyle::caption().color(ACCENT));
        }
    }
}

fn draw_failed(ui: &mut Ui, st: &mut AppState, r: Rect, p: Problem) {
    let r = Rect::new(r.x, r.y + 18.0, r.w.min(420.0), r.h);
    let y = headline(ui, r, p.title());
    let y = para(ui, Rect::new(r.x, y + 4.0, r.w, 60.0), &p.line(), palette::TEXT_DIM) + 14.0;
    let mut list: Vec<(&str, &str, Option<Icon>, PillStyle)> = Vec::new();
    let mut cmds = Vec::new();
    if p == Problem::Capture(CaptureIssue::MicDenied) {
        list.push(("notes.mic-settings", "Open microphone settings", Some(Icon::Open), PillStyle::Primary(ACCENT)));
        cmds.push(Command::OpenUrl(MIC_SETTINGS.into()));
    }
    if p == Problem::ChatGptSignedOut {
        list.push(("notes.codex-signin-failed", "Sign in to Codex", Some(Icon::Open), PillStyle::Primary(ACCENT)));
        cmds.push(Command::Notes(NotesCmd::SignInCodex));
    }
    let kept = st.ui.notes_kept;
    if kept && p.retryable() {
        let label = if matches!(p, Problem::Unfinished | Problem::ChatGptSignedOut) { "Create report" } else { "Try again" };
        list.push(("notes.retry", label, None, PillStyle::Primary(ACCENT)));
        cmds.push(Command::Notes(NotesCmd::Retry));
    }
    if kept {
        list.push(("notes.discard", "Throw away", Some(Icon::Trash), PillStyle::Utility));
        cmds.push(Command::Notes(NotesCmd::Discard));
    } else {
        list.push(("notes.done", "OK", None, PillStyle::Utility));
        cmds.push(Command::Notes(NotesCmd::Done));
    }
    for (clicked, cmd) in buttons(ui, r.x, y, &list).into_iter().zip(cmds) {
        if clicked {
            st.cmd(cmd);
        }
    }
}
