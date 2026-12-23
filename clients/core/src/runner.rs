//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--listen] [--mode dry-run|background|guide|drive] [--private NAME]
//!                  [--seconds N] [--yes] [--drive-consent] [--ui] [--confirm-approve]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation. `--ui` on the real
//! Windows client shows a pill that can approve them. `--listen` stays
//! connected and keeps sending frames, without submitting a task, so MCP
//! can attach to the idle session. Drive mode posts the real mouse and
//! keyboard and is refused unless the user also passes `--drive-consent`.

use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::consent;
use crate::disclosure;
use crate::fakes;
use crate::owner;
use crate::privacy::{CaptureScope, TargetBinding, private_display};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::safety::ConfirmPolicy;
use crate::session::{ANOTHER_FREEFALL, Client, ClientConfig, UserMonitor};
use crate::transport::{Transport, WsTransport};
use crate::ui::{UiAction, UiBridge, UiConfirm, UiState};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// `--seconds` was given. A `--text` run still uses `seconds` (default
    /// 30); `--listen` without `--seconds` has no time limit.
    pub seconds_given: bool,
    /// Stay connected after the first frame, without submitting a task.
    pub listen: bool,
    /// Accept the recipients the run names without being asked (real runs
    /// ask in the terminal before the first frame).
    pub yes: bool,
    /// Accept that drive mode posts the real mouse pointer and keyboard.
    pub drive_consent: bool,
    /// Show the Windows pill (real Windows client only).
    pub ui: bool,
    /// Answer every safety-gate confirmation yes without asking (no UI).
    /// Use only when a run is unattended on purpose.
    pub approve: bool,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
        seconds_given: false,
        listen: false,
        yes: false,
        drive_consent: false,
        ui: false,
        approve: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => {
                a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?;
                a.seconds_given = true;
            }
            "--fake" => a.fake = true,
            "--listen" => a.listen = true,
            "--yes" => a.yes = true,
            "--drive-consent" => a.drive_consent = true,
            "--ui" => a.ui = true,
            "--confirm-approve" => a.approve = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    // NOTE: the drive fixes from the #55 review have not yet been verified
    // on a real Windows desktop: held keys left out of the modifier guard
    // and released on Esc twice, takeover, a cut-short SendInput and exit
    // (plan::Held, Input::release_all, Client's Drop); takeover firing while
    // a batch runs (Client::poll_user before every command); drive points
    // and keys refused outside the target in Private mode
    // (keys::require_on_target). All are built and tested with fakes.
    if a.mode == Mode::Drive && !a.drive_consent {
        return Err(
            "drive mode posts real mouse and keyboard input: add --drive-consent to allow it (optionally with --private APP to limit it to one app)"
                .into(),
        );
    }
    // Background acts only on a bound app, and only --private binds one: a full
    // screen session would answer every acting line with no_target_app (#1155).
    if a.mode == Mode::Background && a.private.is_none() {
        return Err("background mode acts on one app: add --private APP, for example --private notepad".into());
    }
    if a.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("--text needs a non-empty request".into());
    }
    if a.listen && a.text.is_some() {
        return Err("--text cannot be used with --listen".into());
    }
    if a.ui && (a.fake || cfg!(not(windows))) {
        return Err("--ui is only for the real Windows client".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT] [--listen] [--mode dry-run|background|guide|drive] [--private NAME] [--seconds N] [--yes] [--drive-consent] [--ui] [--confirm-approve]";

/// Time limit of a `--listen` run: none unless `--seconds` was given (the
/// 30 s default of a `--text` run does not apply).
fn listen_budget(a: &Args) -> Option<Duration> {
    a.seconds_given.then(|| Duration::from_secs(a.seconds))
}

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";
/// Brain errors that refuse the request itself: the model has no key, or a
/// scripted demo model was asked to act outside dry-run.
const REFUSED_REQUEST: [&str; 2] = ["missing_key", "dry_run_only"];
/// What a run without `--text` or `--listen` prints: it captured nothing.
pub const NO_SCREEN_SENT: &str = "connected, no screen sent (no --text: connection check only)";
/// Printed once `--listen` has connected and sent the first frame.
pub const LISTENING: &str = "listening: connected; press Esc twice to take control";
/// Printed for a brain this launch did not start: it holds no token we
/// gave it, so it cannot prove what it is.
pub const NOT_VERIFIED: &str = "brain not verified: this launch did not start the brain";

/// The binaries' exit code for a run: 0 when the task finished (or there was
/// no task, only a connection check), 3 when another Freefall's brain refused
/// the run, 1 with the reason on stderr otherwise.
/// Lines already went to stdout, so a failed task still shows its results.
pub fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            if e.starts_with(ANOTHER_FREEFALL) {
                ANOTHER_FREEFALL_EXIT
            } else {
                1
            }
        }
    }
}

/// The exit code when another Freefall's brain refused this run: the Start
/// menu entry tells the user to close that Freefall instead of starting a
/// second brain that cannot get the port.
pub const ANOTHER_FREEFALL_EXIT: i32 = 3;

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    let mut hooks = RunHooks::fake();
    if !a.fake {
        hooks.consent = Some(consent::Gate::terminal(a.yes));
    }
    exit_code(run_with_output(client_name, &a, backends, hooks, |line| {
        println!("{line}")
    }))
}

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
    /// The consent step before the first frame. None only for `--fake`
    /// runs, which send the fixture frame, never this computer's screen.
    pub consent: Option<consent::Gate>,
    /// The owner token of the brain this run started itself (Windows starts
    /// the bundled brain). None: the token a launcher put in the environment
    /// for this brain URL, if any (`owner::from_env`).
    pub owner_token: Option<String>,
    /// The pill (or a fake). None: no UI, confirmations follow `ClientConfig`.
    pub ui: Option<Box<dyn UiBridge>>,
}

impl RunHooks {
    /// The hooks of a `--fake` run: the fake target, no user input, no
    /// consent step.
    pub fn fake() -> Self {
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
            consent: None,
            owner_token: None,
            ui: None,
        }
    }
}

/// Connect, send one request (or stay in `--listen`), answer the brain until
/// the task ends, listen stops, or time is up.
/// A timeout or a task the brain stopped is an error; its lines are dropped
/// (the binaries use [`run_with_output`], which prints them first).
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(client_name, a, backends, RunHooks::fake())
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    run_with_output(client_name, a, backends, hooks, |line| lines.push(line))?;
    Ok(lines)
}

/// [`run_with`] that hands each line to `output` as it comes, so command
/// results and replies stay visible even when the task fails.
pub fn run_with_output(
    client_name: &str,
    a: &Args,
    backends: Backends,
    mut hooks: RunHooks,
    mut output: impl FnMut(String),
) -> Result<(), String> {
    // Don't submit a task the client would abandon at once.
    if a.listen && a.text.is_some() {
        return Err("--text cannot be used with --listen".into());
    }
    if a.text.is_some() && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    let mut cfg = ClientConfig::new(client_name);
    // A brain this launch started proves its token before anything is sent
    // (Session::start fails otherwise); any other brain is named unverified.
    cfg.owner_token = hooks.owner_token.clone().or_else(|| owner::from_env(&a.brain));
    let verified = cfg.owner_token.is_some();
    cfg.mode = a.mode;
    cfg.drive_consent = a.mode == Mode::Drive && a.drive_consent;
    // The pill asks; a headless client (and the 313715f Approve test helper) stay as they were.
    if a.ui || hooks.ui.is_some() {
        cfg.confirm = ConfirmPolicy::Ask;
    }
    // --confirm-approve answers every confirmation yes without asking; it wins over --ui.
    if a.approve {
        cfg.confirm = ConfirmPolicy::Approve;
    }
    if let Some(name) = &a.private {
        // Select once. Capture still checks the bound instance on every frame.
        let display = if cfg.platform.as_deref() == Some("windows") {
            match backends.capture.displays().as_slice() {
                [] => return Err("no display".into()),
                [only] => only.id,
                displays => private_display(hooks.target, displays, &backends.capture.windows())
                    .ok_or_else(|| format!("no visible window of {name:?} on any display"))?,
            }
        } else {
            1
        };
        cfg.scope = CaptureScope::Private {
            display,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    let created = c.start(Duration::from_secs(5))?;
    output(format!("session {} with {}", created.session, created.brain));
    if verified {
        output("brain verified: it is the brain this launch started".into());
    } else {
        output(format!("{NOT_VERIFIED} at {}", a.brain));
    }
    output(disclosure::line(&created, &disclosure::env_base_url));
    // No request, no frame: a bare launch (the Linux menu entry, the Windows
    // Start menu check) only checks the connection and sends no frame. The
    // binaries give such a run the fake backends, so no screen backend (on
    // Wayland, the screen-share dialog) is even opened. `--listen` is not a
    // bare launch: it captures and stays connected.
    if a.text.is_none() && !a.listen {
        output(NO_SCREEN_SENT.into());
        return Ok(());
    }
    // Real runs: the user accepts the recipients before the first frame.
    if let Some(gate) = &mut hooks.consent {
        // A brain on another machine receives the screen itself.
        let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
        recipients.extend(disclosure::brain_recipient(&a.brain));
        gate.check(&recipients, &mut output)?;
    }
    let sent = c.capture_once()?;
    for line in log_lines("capture", c.log.drain(..)) {
        output(line);
    }
    if !sent {
        // A refused first capture (Private-mode plan or guard) used to leave
        // no trace: the run exited 0 with nothing on screen (#793).
        output("first capture sent no frame".into());
    }
    let start = Instant::now();
    let outcome = if a.listen {
        // Idle MCP control needs a connected session that keeps sending
        // frames. Never submit a task in listen mode.
        output(LISTENING.into());
        wait_while_listening(
            &mut c,
            listen_budget(a),
            a.seconds,
            || start.elapsed(),
            &mut output,
            hooks.ui.as_deref(),
            a.ui,
        )
    } else {
        c.send_text(a.text.as_deref().expect("--text run"))?;
        wait_for_task(
            &mut c,
            Duration::from_secs(a.seconds),
            || start.elapsed(),
            &mut output,
            hooks.ui.as_deref(),
            a.ui,
        )
    };
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    // Listen mode already printed results as they arrived.
    if !a.listen {
        for r in &c.results {
            output(format!(
                "{} ok={} {}",
                r.cmd_id,
                r.ok,
                r.error.as_deref().unwrap_or_default()
            ));
        }
        for s in &c.said {
            output(format!("say: {s}"));
        }
    }
    if c.stopped() {
        output("stopped: Esc pressed twice".into());
    }
    if !released.is_empty() {
        output(format!("released: {}", released.join(", ")));
    }
    // Windows Background input refusals, one hint per command (public #900).
    for hint in c.refusal_hints() {
        output(hint);
    }
    // The rest of the session log: capture refusals, brain errors,
    // confirmations and release failures (public #907, #806).
    for line in log_lines("log", c.log.drain(..)) {
        output(line);
    }
    outcome
}

/// Session log lines for the terminal, each with `prefix`. A run whose
/// target stays hidden logs the same refusal on every capture, so repeats
/// in a row print once with a count.
pub fn log_lines(prefix: &str, log: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut runs: Vec<(String, usize)> = Vec::new();
    for line in log {
        match runs.last_mut() {
            Some((last, n)) if *last == line => *n += 1,
            _ => runs.push((line, 1)),
        }
    }
    runs.into_iter()
        .map(|(line, n)| match n {
            1 => format!("{prefix}: {line}"),
            n => format!("{prefix}: {line} (x{n})"),
        })
        .collect()
}

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
    output: &mut impl FnMut(String),
    ui: Option<&dyn UiBridge>,
    ui_flag: bool,
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    loop {
        let remaining = budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            break;
        }
        let was_control = c.in_control();
        c.poll_user()?;
        if c.in_control() && !was_control {
            output("you have control".into());
        }
        tick_ui(c, ui, output)?;
        if c.stopped() {
            return Ok(());
        }
        let event = c.pump(pump_timeout(c, remaining, ui.is_some() || ui_flag))?;
        tick_ui(c, ui, output)?;
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        match event {
            Some(BrainEvent::TaskUpdated(t)) => match t.state.as_str() {
                "done" => return Ok(()),
                "stopped" => return Err("task stopped".into()),
                _ => {}
            },
            // The brain refused the request before any task existed: no task
            // will ever end, so stop now with its words instead of waiting
            // out --seconds and saying "timed out".
            Some(BrainEvent::Error(e)) if REFUSED_REQUEST.contains(&e.code.as_str()) => return Err(e.message),
            _ => {}
        }
        // A read can cross both the refresh interval and the task timeout.
        let now = elapsed();
        if now >= budget {
            break;
        }
        if now.saturating_sub(last_frame) >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = elapsed();
        }
    }
    Err(TASK_TIMEOUT.into())
}

/// How many results, `say` lines and labels have already been printed.
struct Printed {
    results: usize,
    said: usize,
    labels: usize,
}

/// Print command results, `say` lines and labels that arrived since the last call.
fn print_arrived<T: Transport>(c: &Client<T>, printed: &mut Printed, output: &mut impl FnMut(String)) {
    for r in &c.results[printed.results..] {
        output(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    printed.results = c.results.len();
    for s in &c.said[printed.said..] {
        output(format!("say: {s}"));
    }
    printed.said = c.said.len();
    for l in &c.labels[printed.labels..] {
        output(format!("label: {l}"));
    }
    printed.labels = c.labels.len();
}

/// Stay connected after the first frame. Pump brain events so commands,
/// element queries and confirmations are handled as during a task; send a
/// frame about every second; print results as they arrive. `Ok` when the
/// user pressed Esc twice, the brain closed the socket, or `budget` ran out.
/// No budget: wait until the user stops or the brain closes. Polls take the
/// remaining budget, so a huge `--seconds` never overflows an `Instant`.
fn wait_while_listening<T: Transport>(
    c: &mut Client<T>,
    budget: Option<Duration>,
    seconds: u64,
    mut elapsed: impl FnMut() -> Duration,
    output: &mut impl FnMut(String),
    ui: Option<&dyn UiBridge>,
    ui_flag: bool,
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    let mut printed = Printed {
        results: 0,
        said: 0,
        labels: 0,
    };
    loop {
        if let Some(budget) = budget
            && budget.saturating_sub(elapsed()).is_zero()
        {
            print_arrived(c, &mut printed, output);
            output(format!("listening: --seconds {seconds} elapsed"));
            return Ok(());
        }
        let was_control = c.in_control();
        c.poll_user()?;
        if c.in_control() && !was_control {
            output("you have control".into());
        }
        tick_ui(c, ui, output)?;
        if c.stopped() {
            print_arrived(c, &mut printed, output);
            return Ok(());
        }
        let remaining = match budget {
            Some(budget) => budget.saturating_sub(elapsed()),
            None => Duration::from_millis(100),
        };
        let timeout = pump_timeout(c, remaining, ui.is_some() || ui_flag);
        if timeout.is_zero() {
            print_arrived(c, &mut printed, output);
            output(format!("listening: --seconds {seconds} elapsed"));
            return Ok(());
        }
        match c.pump(timeout) {
            Ok(_) => {}
            Err(e) if e.starts_with("brain closed the session") => {
                print_arrived(c, &mut printed, output);
                output(format!("listening: {e}"));
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        tick_ui(c, ui, output)?;
        if c.stopped() {
            print_arrived(c, &mut printed, output);
            return Ok(()); // Esc twice while a batch ran
        }
        print_arrived(c, &mut printed, output);
        let now = elapsed();
        if let Some(budget) = budget
            && now >= budget
        {
            output(format!("listening: --seconds {seconds} elapsed"));
            return Ok(());
        }
        if now.saturating_sub(last_frame) >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = elapsed();
        }
    }
}

/// Keep the pump short while the pill is up or a confirmation is waiting so
/// clicks and the countdown are felt quickly.
fn pump_timeout<T: Transport>(c: &Client<T>, remaining: Duration, ui_on: bool) -> Duration {
    let cap = if ui_on || c.pending_confirm().is_some() || c.in_control() {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(100)
    };
    remaining.min(cap)
}

fn ui_state<T: Transport>(c: &Client<T>) -> UiState {
    let confirm = c.pending_confirm().map(|p| UiConfirm {
        summary: p.summary.clone(),
        seconds_left: p.seconds_left(),
    });
    let status = if confirm.is_some() {
        "Waiting for approval".into()
    } else if c.in_control() {
        "You have control".into()
    } else {
        match c.label() {
            Some("Working") => "Working".into(),
            Some(other) if !other.is_empty() => other.to_string(),
            _ => "Listening".into(),
        }
    };
    UiState {
        status,
        in_control: c.in_control(),
        confirm,
    }
}

fn tick_ui<T: Transport>(
    c: &mut Client<T>,
    ui: Option<&dyn UiBridge>,
    output: &mut impl FnMut(String),
) -> Result<(), String> {
    c.expire_confirm()?;
    let Some(ui) = ui else {
        return Ok(());
    };
    ui.show(&ui_state(c));
    for action in ui.actions() {
        match action {
            UiAction::TakeControl => {
                let was = c.in_control();
                c.take_control()?;
                if !was {
                    output("you have control".into());
                }
            }
            UiAction::GiveBack => {
                c.give_back_control()?;
                output("control given back".into());
            }
            UiAction::Disconnect => {
                c.disconnect()?;
                output("disconnected from the pill".into());
            }
            UiAction::Approve => c.resolve_confirm(true)?,
            UiAction::Deny => c.resolve_confirm(false)?,
        }
    }
    ui.show(&ui_state(c));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_lines_prefix_each_line_and_count_repeats() {
        // public #907: a hidden Private-mode target logs one refusal per
        // capture; the exit print says it once with a count.
        let log = [
            "no frame: NoTargetWindow",
            "no frame: NoTargetWindow",
            "brain error x: y",
            "no frame: NoTargetWindow",
        ];
        assert_eq!(
            log_lines("log", log.map(String::from)),
            [
                "log: no frame: NoTargetWindow (x2)",
                "log: brain error x: y",
                "log: no frame: NoTargetWindow",
            ]
        );
        assert!(log_lines("capture", Vec::new()).is_empty());
    }

    #[test]
    fn a_session_with_an_owner_token_needs_the_brains_matching_proof() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        // `answer`: what the brain puts in owner_proof for the nonce it got.
        let start = |answer: fn(&str, &str) -> Option<String>| {
            let (transport, mut brain) = mem_pair();
            let brain_token = token.clone();
            let brain_side = std::thread::spawn(move || {
                let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                    panic!("no session.create");
                };
                let create: Value = serde_json::from_str(&create).unwrap();
                let data = &create["data"];
                let nonce = data["owner_nonce"].as_str().unwrap().to_string();
                assert_eq!(nonce.len(), 64);
                assert_eq!(
                    data["owner_proof"].as_str().unwrap(),
                    owner::proof(&brain_token, owner::Role::App, &nonce),
                    "the client proves the token, never sends it"
                );
                assert!(!create.to_string().contains(&brain_token));
                let mut created = json!({"session": "s_1", "brain": "test"});
                if let Some(p) = answer(&brain_token, &nonce) {
                    created["owner_proof"] = p.into();
                }
                brain
                    .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                    .unwrap();
            });
            let mut cfg = ClientConfig::new("test");
            cfg.owner_token = Some(token.clone());
            let mut c = Client::new(cfg, transport, fakes::backends(None).0);
            let result = c.start(Duration::from_secs(5)).map(|_| ());
            brain_side.join().unwrap();
            result
        };
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::Brain, n))), Ok(()));
        let not_ours = Err(crate::session::NOT_OURS.to_string());
        assert_eq!(start(|_, _| None), not_ours, "a brain without the token");
        // The app's proof sent back (a replay) is not the brain's.
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::App, n))), not_ours);
    }

    #[test]
    fn nothing_the_brain_sends_before_its_proof_is_acted_on() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        let (transport, mut brain) = mem_pair();
        let brain_token = token.clone();
        let brain_side = std::thread::spawn(move || {
            let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                panic!("no session.create");
            };
            let create: Value = serde_json::from_str(&create).unwrap();
            let nonce = create["data"]["owner_nonce"].as_str().unwrap().to_string();
            // Before session.created: a click, an element query and a
            // confirmation. A brain that is not ours must not get any of them run.
            let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "mode": "background"}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 0.0, 1, &click))
                .unwrap();
            let query = json!({"query_id": "q_1"});
            brain
                .send_text(encode(ev::AX_QUERY, Some("s_1"), 0.0, 2, &query))
                .unwrap();
            let confirm = json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 5.0});
            brain
                .send_text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.0, 3, &confirm))
                .unwrap();
            let proof = owner::proof(&brain_token, owner::Role::Brain, &nonce);
            let created = json!({"session": "s_1", "brain": "test", "owner_proof": proof});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 4, &created))
                .unwrap();
            // Everything the client sent after its session.create.
            let mut sent = Vec::new();
            while let Ok(Some(Incoming::Text(t))) = brain.recv(Duration::from_millis(300)) {
                sent.push(t);
            }
            sent
        });
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let mut cfg = ClientConfig::new("test");
        cfg.owner_token = Some(token);
        cfg.mode = Mode::Background;
        cfg.confirm = crate::safety::ConfirmPolicy::Approve;
        let mut c = Client::new(cfg, transport, backends);
        let created = c.start(Duration::from_secs(5)).unwrap();
        assert_eq!(created.session, "s_1");
        drop(c);
        let sent = brain_side.join().unwrap();
        assert!(sent.is_empty(), "nothing went back to the brain: {sent:?}");
        assert!(h.posted.borrow().is_empty(), "no input was posted");
        assert!(h.ax_reads.borrow().is_empty(), "no element table was read");
    }

    #[test]
    fn a_brain_that_serves_another_freefall_is_named_plainly() {
        use crate::session::ANOTHER_FREEFALL;
        assert_eq!(exit_code(Err(ANOTHER_FREEFALL.into())), ANOTHER_FREEFALL_EXIT);
        assert_eq!(exit_code(Err("cannot reach the brain: refused".into())), 1);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// What a stub brain received: frames, and the kinds of text messages.
    #[derive(Debug)]
    struct Received {
        frames: usize,
        kinds: Vec<String>,
    }

    /// A WebSocket brain on a free loopback port that answers
    /// `session.created` with `created` and ends any task at once.
    fn stub_brain(created: serde_json::Value) -> (String, std::thread::JoinHandle<Received>) {
        use crate::protocol::{encode, ev};
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut got = Received {
                frames: 0,
                kinds: Vec::new(),
            };
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(_) => got.frames += 1,
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        let reply = match kind.as_str() {
                            ev::SESSION_CREATE => Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created)),
                            ev::INPUT_TEXT_APPEND => {
                                let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                                Some(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
                            }
                            _ => None,
                        };
                        got.kinds.push(kind);
                        if let Some(reply) = reply {
                            ws.send(Message::text(reply)).unwrap();
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            got
        });
        (url, handle)
    }

    fn anthropic_brain() -> serde_json::Value {
        serde_json::json!({
            "session": "s_1", "brain": "freefall/0.2",
            "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off", "voice_local": false
        })
    }

    /// The hooks of a real run, with a consent gate that answers `answers`
    /// in order and records each question.
    fn real_hooks(
        path: &std::path::Path,
        answers: &[Option<&str>],
    ) -> (RunHooks, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = asked.clone();
        let mut answers: Vec<Option<String>> = answers.iter().rev().map(|a| a.map(String::from)).collect();
        let gate = consent::Gate::new(
            Some(path.to_path_buf()),
            false,
            Box::new(move |q: &str| {
                log.borrow_mut().push(q.to_string());
                answers.pop().flatten()
            }),
        );
        let hooks = RunHooks {
            consent: Some(gate),
            ..RunHooks::fake()
        };
        (hooks, asked)
    }

    fn consent_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("freefall-runner-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(consent::FILE)
    }

    #[test]
    fn a_bare_launch_connects_and_sends_no_frame() {
        // The Linux menu entry runs `freefall` with no arguments: it used to
        // send one full-screen frame before looking at --text.
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url])).unwrap();
        let path = consent_file("bare");
        let (hooks, asked) = real_hooks(&path, &[]);
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(got.frames, 0, "{out:?}");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(
            out.iter().any(|l| l.starts_with("connected, no screen sent")),
            "{out:?}"
        );
        assert!(asked.borrow().is_empty(), "nothing to consent to");
    }

    #[test]
    fn a_real_run_names_the_recipients_and_waits_for_a_yes_before_the_first_frame() {
        let path = consent_file("ask");
        let args = |url: &str| parse_args(&s(&["--brain", url, "--text", "hi", "--seconds", "5"])).unwrap();

        // No one answers (no terminal): no frame, no request.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[None]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert!(err.starts_with("no screen sent"), "{err}");
        assert_eq!(got.frames, 0);
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(asked.borrow()[0].contains("to Anthropic"), "{:?}", asked.borrow());
        assert!(!path.exists());

        // Enter: the frame and the request go out, and the yes is kept.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, _) = real_hooks(&path, &[Some("\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.frames >= 1, "{out:?}");
        assert!(out.contains(&"consent: accepted for Anthropic".to_string()), "{out:?}");

        // The same recipients on the next run: no question.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[]);
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap();
        assert!(brain.join().unwrap().frames >= 1);
        assert!(asked.borrow().is_empty());

        // A hosted safety check adds OpenAI: ask again before any frame.
        let mut more = anthropic_brain();
        more["decider"] = "openai:gpt-6-luna".into();
        let (url, brain) = stub_brain(more);
        let (hooks, asked) = real_hooks(&path, &[Some("n\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, "no screen sent: you did not accept");
        assert_eq!(brain.join().unwrap().frames, 0);
        assert!(asked.borrow()[0].contains("OpenAI is new"), "{:?}", asked.borrow());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn yes_is_a_flag() {
        assert!(parse_args(&s(&["--yes"])).unwrap().yes);
        assert!(!parse_args(&s(&[])).unwrap().yes);
    }

    #[test]
    fn drive_consent_is_a_flag() {
        assert!(parse_args(&s(&["--drive-consent"])).unwrap().drive_consent);
        assert!(!parse_args(&s(&[])).unwrap().drive_consent);
    }

    #[test]
    fn confirm_approve_is_a_flag() {
        assert!(parse_args(&s(&["--confirm-approve"])).unwrap().approve);
        assert!(!parse_args(&s(&[])).unwrap().approve);
        assert!(USAGE.contains("--confirm-approve"));
    }

    #[test]
    fn ui_is_only_for_the_real_windows_client() {
        assert!(!parse_args(&s(&[])).unwrap().ui);
        let err = parse_args(&s(&["--ui", "--fake"])).unwrap_err();
        assert_eq!(err, "--ui is only for the real Windows client");
        #[cfg(not(windows))]
        {
            let err = parse_args(&s(&["--ui"])).unwrap_err();
            assert_eq!(err, "--ui is only for the real Windows client");
        }
        #[cfg(windows)]
        {
            assert!(parse_args(&s(&["--ui"])).unwrap().ui);
        }
    }

    #[test]
    fn a_refused_request_ends_at_once_with_the_brains_words() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let cases = [
            (
                "freefall-windows/0.2",
                "missing_key",
                "No key for OpenRouter. Run setx OPENROUTER_API_KEY <your key> in a terminal, then start Freefall again.",
            ),
            (
                "freefall-linux/0.2",
                "missing_key",
                "No key for OpenRouter. Run export OPENROUTER_API_KEY=<your key>, then start Freefall from that terminal.",
            ),
            (
                "freefall-linux/0.2",
                "dry_run_only",
                "The demo model only runs in dry run.",
            ),
        ];
        for (client, code, message) in cases {
            let (transport, mut brain) = mem_pair();
            let mut c = Client::new(ClientConfig::new(client), transport, fakes::backends(None).0);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            let error = json!({"code": code, "message": message});
            brain.send_text(encode(ev::ERROR, Some("s_1"), 1.0, 2, &error)).unwrap();
            // The clock stands still for a few reads: without the fix the
            // loop waits out the whole budget and says "timed out".
            let budget = Duration::from_secs(30);
            let mut clock = [0, 0, 0, 0].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(
                &mut c,
                budget,
                || clock.next().unwrap_or(budget),
                &mut |_| {},
                None,
                false,
            );
            assert_eq!(outcome, Err(message.to_string()), "{client} {code}");
        }
    }

    #[test]
    fn refresh_only_while_the_task_is_pending() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let check = |states: &[&str], seconds, expected, frames| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            for (i, state) in states.iter().enumerate() {
                let task = json!({"task_id": 1, "state": state, "title": "test"});
                brain
                    .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, i as u64 + 2, &task))
                    .unwrap();
            }
            // The first read reaches the one-second refresh boundary.
            let budget = Duration::from_secs(seconds);
            let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(
                &mut c,
                budget,
                || clock.next().unwrap_or(budget),
                &mut |_| {},
                None,
                false,
            );
            assert_eq!(outcome, expected);
            assert_eq!(*h.grabs.borrow(), frames);
            assert_eq!(h.ax_reads.borrow().len(), frames as usize);
        };
        check(&["done"], u64::MAX, Ok(()), 1);
        check(&["stopped"], 2, Err("task stopped".into()), 1);
        check(&["active"], 1, Err(TASK_TIMEOUT.into()), 1);
        check(&["active", "done"], 2, Ok(()), 2);
    }

    const DRIVE_CONSENT: &str = "drive mode posts real mouse and keyboard input: add --drive-consent to allow it (optionally with --private APP to limit it to one app)";

    #[test]
    fn dry_run_is_the_default_and_drive_needs_consent() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--text", "  "])).is_err());
        assert_eq!(parse_args(&s(&["--mode", "drive"])).unwrap_err(), DRIVE_CONSENT);
        let drive = parse_args(&s(&["--mode", "drive", "--drive-consent"])).unwrap();
        assert_eq!(
            (drive.mode, drive.drive_consent, drive.private.as_deref()),
            (Mode::Drive, true, None)
        );
        assert_eq!(
            parse_args(&s(&["--listen", "--mode", "drive"])).unwrap_err(),
            DRIVE_CONSENT
        );
        let private_listen = parse_args(&s(&[
            "--listen",
            "--mode",
            "drive",
            "--drive-consent",
            "--yes",
            "--private",
            "notepad",
        ]))
        .unwrap();
        assert!(private_listen.listen && private_listen.yes && private_listen.drive_consent);
        assert_eq!(private_listen.private.as_deref(), Some("notepad"));
        let full_listen = parse_args(&s(&["--mode", "drive", "--drive-consent", "--listen"])).unwrap();
        assert!(full_listen.listen && full_listen.drive_consent && full_listen.private.is_none());
        assert!(USAGE.contains("--mode dry-run|background|guide|drive"));
        assert!(USAGE.contains("--drive-consent"));
        assert!(USAGE.contains("--ui"));
        assert!(
            parse_args(&s(&["--mode", "background"]))
                .unwrap_err()
                .contains("--private"),
            "full screen binds no app, so background could never act"
        );
        for mode in ["dry-run", "guide"] {
            assert!(parse_args(&s(&["--mode", mode])).is_ok(), "{mode} needs no --private");
        }
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
        let listen = parse_args(&s(&["--fake", "--listen"])).unwrap();
        assert!(listen.listen && listen.text.is_none() && !listen.seconds_given);
        assert_eq!(
            listen_budget(&listen),
            None,
            "--listen without --seconds has no 30 s limit"
        );
        assert_eq!(
            listen_budget(&parse_args(&s(&["--listen", "--seconds", "5"])).unwrap()),
            Some(Duration::from_secs(5))
        );
        let both = parse_args(&s(&["--listen", "--text", "hi"])).unwrap_err();
        assert!(both.contains("--text") && both.contains("--listen"), "{both}");
        assert!(
            parse_args(&s(&["--listen", "--mode", "background"]))
                .unwrap_err()
                .contains("--private")
        );
    }

    /// A WebSocket brain that answers `session.create` and then runs `after`
    /// on the open socket (listen tests: send commands, keep reading, close).
    fn listen_brain(
        created: serde_json::Value,
        after: impl FnOnce(&mut tungstenite::WebSocket<std::net::TcpStream>) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<Received>) {
        use crate::protocol::{encode, ev};
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut got = Received {
                frames: 0,
                kinds: Vec::new(),
            };
            loop {
                match ws.read() {
                    Ok(Message::Binary(_)) => got.frames += 1,
                    Ok(Message::Text(text)) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        if kind == ev::SESSION_CREATE {
                            ws.send(Message::text(encode(
                                ev::SESSION_CREATED,
                                Some("s_1"),
                                0.0,
                                1,
                                &created,
                            )))
                            .unwrap();
                        }
                        got.kinds.push(kind);
                        if got.kinds.len() == 1 {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => return got,
                    Ok(_) => {}
                }
            }
            after(&mut ws);
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(_) => got.frames += 1,
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        got.kinds.push(v["type"].as_str().unwrap_or_default().to_string());
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            got
        });
        (url, handle)
    }

    #[test]
    fn listen_connects_sends_no_task_and_stays_until_seconds() {
        // Stay up while the brain keeps the socket open; --seconds 1 ends it.
        // A one-shot connection check would return at once; this run must last
        // about the --seconds budget.
        let (url, brain) = listen_brain(anthropic_brain(), |_ws| {
            std::thread::sleep(Duration::from_millis(1200));
        });
        let a = parse_args(&s(&["--brain", &url, "--fake", "--listen", "--seconds", "1"])).unwrap();
        let mut out = Vec::new();
        let started = std::time::Instant::now();
        run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |l| out.push(l)).unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(800),
            "listen ended before --seconds: {:?}",
            started.elapsed()
        );
        let got = brain.join().unwrap();
        assert!(got.frames >= 1, "{out:?} {got:?}");
        assert!(
            !got.kinds.iter().any(|k| k == crate::protocol::ev::INPUT_TEXT_APPEND),
            "{:?}",
            got.kinds
        );
        assert!(out.iter().any(|l| l == LISTENING), "{out:?}");
        assert!(out.iter().any(|l| l == "listening: --seconds 1 elapsed"), "{out:?}");
    }

    #[test]
    fn listen_without_seconds_is_not_the_thirty_second_default() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let (backends, h) = fakes::backends(None);
        let mut c = Client::new(ClientConfig::new("test"), transport, backends);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &json!({"session": "s_1", "brain": "test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        c.capture_once().unwrap();
        // Clock jumps past the 30 s default; with no budget the loop stays
        // until the brain closes, which is a clean stop.
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(brain);
        });
        let mut clock = [Duration::ZERO]
            .into_iter()
            .chain(std::iter::repeat(Duration::from_secs(31)));
        let mut out = Vec::new();
        wait_while_listening(
            &mut c,
            None,
            30,
            || clock.next().unwrap(),
            &mut |l| out.push(l),
            None,
            false,
        )
        .unwrap();
        closer.join().unwrap();
        assert!(*h.grabs.borrow() >= 1);
        assert!(out.iter().any(|l| l.starts_with("listening: brain closed")), "{out:?}");
        assert!(!out.iter().any(|l| l.contains("elapsed")), "{out:?}");
    }

    #[test]
    fn listen_seconds_ends_the_wait() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &json!({"session": "s_1", "brain": "test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        c.capture_once().unwrap();
        let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
        let mut out = Vec::new();
        wait_while_listening(
            &mut c,
            Some(Duration::from_secs(1)),
            1,
            || clock.next().unwrap_or(Duration::from_secs(1)),
            &mut |l| out.push(l),
            None,
            false,
        )
        .unwrap();
        assert!(out.iter().any(|l| l == "listening: --seconds 1 elapsed"), "{out:?}");
    }

    #[test]
    fn listen_sends_frames_while_idle() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let (backends, h) = fakes::backends(None);
        let mut c = Client::new(ClientConfig::new("test"), transport, backends);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &json!({"session": "s_1", "brain": "test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        c.capture_once().unwrap();
        assert_eq!(*h.grabs.borrow(), 1);
        // First read sits at the one-second refresh; the next hits the budget.
        let mut clock = [0, 1, 1, 2].into_iter().map(Duration::from_secs);
        wait_while_listening(
            &mut c,
            Some(Duration::from_secs(2)),
            2,
            || clock.next().unwrap_or(Duration::from_secs(2)),
            &mut |_| {},
            None,
            false,
        )
        .unwrap();
        assert!(*h.grabs.borrow() >= 2, "idle listen must keep sending frames");
    }

    #[test]
    fn listen_answers_commands_queries_and_confirmations() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let mut cfg = ClientConfig::new("test");
        cfg.mode = Mode::DryRun;
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: FAKE_TARGET,
            name: "Fixture".into(),
        };
        let mut c = Client::new(cfg, transport, backends);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &json!({"session": "s_1", "brain": "test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        c.capture_once().unwrap();

        // Backends are not Send, so the listen loop stays on this thread and
        // the fake brain runs on the other. Dropping the brain ends listen.
        let sender = std::thread::spawn(move || {
            while let Ok(Some(Incoming::Text(_) | Incoming::Binary(_))) = brain.recv(Duration::from_millis(20)) {}
            let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "frame_seq": 1, "mode": "dry-run"}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 1.0, 2, &click))
                .unwrap();
            brain
                .send_text(encode(ev::AX_QUERY, Some("s_1"), 1.0, 3, &json!({"query_id": "q_1"})))
                .unwrap();
            brain
                .send_text(encode(
                    ev::CONFIRM_REQUEST,
                    Some("s_1"),
                    1.0,
                    4,
                    &json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 5.0}),
                ))
                .unwrap();
            brain
                .send_text(encode(ev::SAY, Some("s_1"), 1.0, 5, &json!({"text": "ready"})))
                .unwrap();
            brain
                .send_text(encode(
                    ev::LABEL_UPDATED,
                    Some("s_1"),
                    1.0,
                    6,
                    &json!({"label": "Listening"}),
                ))
                .unwrap();
            let mut kinds = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                match brain.recv(Duration::from_millis(50)) {
                    Ok(Some(Incoming::Text(t))) => {
                        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                        kinds.push(v["type"].as_str().unwrap_or_default().to_string());
                        if kinds.iter().any(|k| k == ev::COMMAND_RESULTS)
                            && kinds.iter().any(|k| k == ev::AX_RESULT)
                            && kinds.iter().any(|k| k == ev::CONFIRM_REPLY)
                        {
                            return kinds;
                        }
                    }
                    Ok(Some(_)) | Ok(None) => {}
                    Err(_) => break,
                }
            }
            kinds
        });
        let mut clock = std::iter::repeat(Duration::ZERO);
        let mut out = Vec::new();
        wait_while_listening(
            &mut c,
            None,
            30,
            || clock.next().unwrap(),
            &mut |l| out.push(l),
            None,
            false,
        )
        .unwrap();
        let kinds = sender.join().unwrap();
        assert!(kinds.iter().any(|k| k == ev::COMMAND_RESULTS), "{kinds:?} {out:?}");
        assert!(kinds.iter().any(|k| k == ev::AX_RESULT), "{kinds:?}");
        assert!(kinds.iter().any(|k| k == ev::CONFIRM_REPLY), "{kinds:?}");
        assert!(c.results.iter().any(|r| r.cmd_id == "c_1" && r.ok), "{:?}", c.results);
        assert!(h.posted.borrow().is_empty(), "dry-run never posts");
        assert!(out.iter().any(|l| l.starts_with("c_1 ok=true")), "{out:?}");
        assert!(out.iter().any(|l| l == "say: ready"), "{out:?}");
        assert!(out.iter().any(|l| l == "label: Listening"), "{out:?}");
        assert!(!kinds.iter().any(|k| k == ev::INPUT_TEXT_APPEND), "{kinds:?}");
    }

    #[test]
    fn listen_stops_on_escape_twice() {
        use crate::protocol::{encode, ev};
        use crate::safety::{UserEvent, UserEventKind};
        use crate::transport::mem_pair;
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &json!({"session": "s_1", "brain": "test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        c.capture_once().unwrap();
        let esc = |t| UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t,
        };
        let mut polls = 0;
        c.set_user_monitor(Box::new(move || {
            polls += 1;
            match polls {
                1 => vec![esc(0.0), esc(0.2)],
                2 => vec![esc(0.5), esc(0.7)],
                _ => vec![],
            }
        }));
        let mut out = Vec::new();
        wait_while_listening(&mut c, None, 30, || Duration::ZERO, &mut |l| out.push(l), None, false).unwrap();
        assert!(c.stopped());
        assert!(c.in_control() == false);
    }

    /// A WebSocket brain that records `session.create` and then stays quiet.
    fn create_brain(created: serde_json::Value) -> (String, std::thread::JoinHandle<serde_json::Value>) {
        use crate::protocol::{encode, ev};
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            loop {
                match ws.read() {
                    Ok(Message::Text(text)) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        if v["type"] == ev::SESSION_CREATE {
                            ws.send(Message::text(encode(
                                ev::SESSION_CREATED,
                                Some("s_1"),
                                0.0,
                                1,
                                &created,
                            )))
                            .unwrap();
                            return v["data"].clone();
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => panic!("no session.create"),
                    Ok(_) => {}
                }
            }
        });
        (url, handle)
    }

    #[test]
    fn drive_with_consent_sends_drive_consent_true_on_session_create() {
        let (url, brain) = create_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url, "--fake", "--mode", "drive", "--drive-consent"])).unwrap();
        run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |_| {}).unwrap();
        let create = brain.join().unwrap();
        assert_eq!(create["mode"], "drive");
        assert_eq!(create["drive_consent"], true);
    }

    #[test]
    fn drive_without_consent_is_refused_by_the_safety_gate() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let (backends, h) = fakes::backends(None);
        let mut cfg = ClientConfig::new("test");
        cfg.mode = Mode::Drive;
        cfg.drive_consent = false;
        let mut c = Client::new(cfg, transport, backends);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &json!({"session": "s_1", "brain": "test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        let Incoming::Text(create) = brain.recv(Duration::from_secs(1)).unwrap().unwrap() else {
            panic!("no session.create");
        };
        let create: serde_json::Value = serde_json::from_str(&create).unwrap();
        assert_eq!(create["data"]["mode"], "drive");
        assert_eq!(create["data"]["drive_consent"], false);
        assert!(c.capture_once().unwrap());
        while let Ok(Some(_)) = brain.recv(Duration::from_millis(20)) {}
        let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"}]});
        brain
            .send_text(encode(ev::COMMANDS, Some("s_1"), 1.0, 2, &click))
            .unwrap();
        c.pump(Duration::from_millis(200)).unwrap();
        assert_eq!(c.results.len(), 1, "{:?}", c.results);
        assert!(!c.results[0].ok);
        assert_eq!(c.results[0].error.as_deref(), Some("bad_command: drive needs consent"));
        assert!(h.posted.borrow().is_empty(), "no input was posted");
    }

    #[test]
    fn a_fake_pill_takes_control_and_approves() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use crate::ui::{UiAction, UiBridge, UiState};
        use serde_json::json;
        use std::cell::RefCell;
        use std::rc::Rc;

        struct FakeUi {
            shows: Rc<RefCell<Vec<UiState>>>,
            approved: Rc<RefCell<bool>>,
            took: Rc<RefCell<bool>>,
        }
        impl UiBridge for FakeUi {
            fn show(&self, state: &UiState) {
                self.shows.borrow_mut().push(state.clone());
            }
            fn actions(&self) -> Vec<UiAction> {
                let pending = self.shows.borrow().last().is_some_and(|s| s.confirm.is_some());
                if pending && !*self.approved.borrow() {
                    *self.approved.borrow_mut() = true;
                    return vec![UiAction::Approve];
                }
                if *self.approved.borrow() && !*self.took.borrow() {
                    *self.took.borrow_mut() = true;
                    return vec![UiAction::TakeControl];
                }
                vec![]
            }
        }

        let (transport, mut brain) = mem_pair();
        let mut cfg = ClientConfig::new("test");
        cfg.confirm = ConfirmPolicy::Ask;
        let mut c = Client::new(cfg, transport, fakes::backends(None).0);
        brain
            .send_text(encode(
                ev::SESSION_CREATED,
                Some("s_1"),
                0.0,
                1,
                &json!({"session": "s_1", "brain": "test"}),
            ))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        c.capture_once().unwrap();
        while let Ok(Some(_)) = brain.recv(Duration::from_millis(20)) {}
        brain
            .send_text(encode(
                ev::CONFIRM_REQUEST,
                Some("s_1"),
                1.0,
                2,
                &json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 60.0}),
            ))
            .unwrap();

        let sender = std::thread::spawn(move || {
            let mut approved = None;
            let mut saw_nack = false;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                match brain.recv(Duration::from_millis(50)) {
                    Ok(Some(Incoming::Text(t))) => {
                        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                        if v["type"] == ev::CONFIRM_REPLY {
                            approved = v["data"]["approved"].as_bool();
                        }
                        if v["type"] == ev::INPUT_NACK {
                            saw_nack = true;
                        }
                        if approved.is_some() && saw_nack {
                            break;
                        }
                    }
                    Ok(Some(_)) | Ok(None) => {}
                    Err(_) => break,
                }
            }
            drop(brain);
            (saw_nack, approved)
        });

        let shows = Rc::new(RefCell::new(Vec::new()));
        let ui = FakeUi {
            shows: shows.clone(),
            approved: Rc::new(RefCell::new(false)),
            took: Rc::new(RefCell::new(false)),
        };
        let mut clock = std::iter::repeat(Duration::ZERO);
        let mut out = Vec::new();
        wait_while_listening(
            &mut c,
            None,
            30,
            || clock.next().unwrap(),
            &mut |l| out.push(l),
            Some(&ui),
            true,
        )
        .unwrap();
        let (saw_nack, approved) = sender.join().unwrap();
        assert_eq!(approved, Some(true), "{out:?}");
        assert!(saw_nack, "TakeControl NACKs: {out:?}");
        assert!(c.in_control());
        assert!(out.iter().any(|l| l == "you have control"), "{out:?}");
        assert!(
            shows.borrow().iter().any(|s| s.confirm.is_some()),
            "{:?}",
            shows.borrow()
        );
    }
}
