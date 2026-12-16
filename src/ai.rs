//! Threads with AI agents, drawn as a conversation like Zed's agent panel.
//!
//! Each message runs an agent CLI in the project folder (`claude -p`, the prompt
//! on stdin, JSON out) and resumes that agent's session for follow-ups. File
//! edits are accepted, so they land in the working tree and show up in the
//! Changes tab. `HYTHE_AGENT_CMD` names another program to run instead, for tests.
//!
//! Agents are not alone: every thread is stored in git (`hythe-threads`), and each
//! agent is told how to message the others and leave notes with the `hythe-agent`
//! command. Address an agent with `@name` (`@opus`, `@fable`, ...); messages agents
//! send each other are delivered by running the addressed agent, up to [`MAX_HOPS`]
//! agent-to-agent steps before it waits for you.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use iced::widget::{button, column, container, row, text, text_input};
use iced::{Alignment, Color, Element, Length, Padding, Task, Theme};

use crate::icons::{icon, Icon};
use crate::{theme, App, Message};

/// How many times agents may hand work to each other before waiting for a person.
pub const MAX_HOPS: u32 = 6;

/// An agent that can take part in a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDef {
    /// Lowercase handle used in `@mentions` and `hythe-agent say`.
    pub name: String,
    pub label: String,
    /// Passed as `--model` to Claude Code.
    pub model: Option<String>,
    /// Another CLI: prompt on stdin, answer on stdout.
    pub plain: Option<String>,
}

fn claude(name: &str, label: &str, model: Option<&str>) -> AgentDef {
    AgentDef { name: name.into(), label: label.into(), model: model.map(str::to_string), plain: None }
}

/// Agent programs found on PATH. Looking costs about a tenth of a second, and `agents()` is
/// asked on every redraw, so it is done once.
fn installed_programs() -> &'static Vec<String> {
    static FOUND: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| hythe_term::known_agents().into_iter().filter(|a| a.installed).map(|a| a.program).collect())
}

/// (handle, label, program on PATH, command that answers one message).
const PLAIN_AGENTS: &[(&str, &str, &str, &str)] = &[
    ("copilot", "Copilot", "copilot", "copilot -s --allow-tool=write --allow-tool=shell(hythe-agent) -p {prompt}"),
    ("codex", "Codex", "codex", "codex exec -"),
    ("gemini", "Gemini", "gemini", "gemini -p {prompt}"),
    ("cursor", "Cursor", "cursor-agent", "cursor-agent -p {prompt}"),
    ("aider", "Aider", "aider", "aider --yes --message {prompt}"),
    ("opencode", "OpenCode", "opencode", "opencode run {prompt}"),
    ("qwen", "Qwen", "qwen", "qwen -p {prompt}"),
    ("amp", "Amp", "amp", "amp -x {prompt}"),
    ("goose", "Goose", "goose", "goose run -t {prompt}"),
    ("crush", "Crush", "crush", "crush run {prompt}"),
];

/// Everyone who can be mentioned: Claude Code with different models, plus other
/// CLIs found on this machine or named in `HYTHE_EXTRA_AGENTS` (`name=command,name2=command`).
pub fn agents() -> Vec<AgentDef> {
    let mut list = vec![
        claude("claude", "Claude", None),
        claude("fable", "Fable", Some("claude-fable-5-1")),
        claude("opus", "Opus", Some("claude-opus-5-5")),
        claude("sonnet", "Sonnet", Some("claude-sonnet-5-5")),
        claude("haiku", "Haiku", Some("claude-haiku-5-5")),
    ];
    // Other agent CLIs found on PATH, run once per message. `{prompt}` is where the
    // message goes; without it the message is sent on stdin. These are best-effort:
    // correct them with HYTHE_EXTRA_AGENTS if your version takes different flags.
    let installed = installed_programs();
    for (name, label, program, cmd) in PLAIN_AGENTS {
        if installed.iter().any(|p| p == program) {
            list.push(AgentDef { name: (*name).into(), label: (*label).into(), model: None, plain: Some((*cmd).into()) });
        }
    }
    if let Ok(extra) = std::env::var("HYTHE_EXTRA_AGENTS") {
        for item in extra.split(',') {
            if let Some((n, cmd)) = item.split_once('=') {
                let name = hythe_git::threads::clean_name(n);
                if !name.is_empty() && !cmd.trim().is_empty() && !list.iter().any(|a| a.name == name) {
                    list.push(AgentDef { label: n.trim().to_string(), name, model: None, plain: Some(cmd.trim().to_string()) });
                }
            }
        }
    }
    list
}

/// Who a message is for: the first `@name` that is a known agent, else Claude.
pub fn route(prompt: &str, known: &[AgentDef]) -> String {
    for word in prompt.split_whitespace() {
        if let Some(n) = word.strip_prefix('@') {
            let n = hythe_git::threads::clean_name(n.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()));
            if known.iter().any(|a| a.name == n) {
                return n;
            }
        }
    }
    "claude".into()
}

/// The thread behind the team chat: `@agent` messages there run in it.
pub const TEAM_THREAD: &str = "t-team-chat";

/// Every known agent mentioned with `@name`, in order, once each.
pub fn mentions(text: &str, known: &[AgentDef]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        if let Some(n) = word.strip_prefix('@') {
            let n = hythe_git::threads::clean_name(n.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()));
            if known.iter().any(|a| a.name == n) && !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// Agents that fit an unfinished `@word` at the end of `input` (all of them for a bare `@`).
pub fn mention_matches(input: &str, known: &[AgentDef]) -> Vec<AgentDef> {
    let Some(tok) = input.rsplit(char::is_whitespace).next() else { return Vec::new() };
    let Some(prefix) = tok.strip_prefix('@') else { return Vec::new() };
    let p = prefix.to_ascii_lowercase();
    known.iter().filter(|a| a.name.starts_with(&p) && a.name != p).cloned().collect()
}

/// GitHub usernames of repository contributors mentioned in a code thread.
/// Only contributors with at least one commit and a verifiable GitHub login qualify.
fn person_mentions(text: &str, repo: &hythe_git::Repo) -> Vec<String> {
    let eligible: HashSet<String> = repo
        .contributors()
        .into_iter()
        .filter(|c| c.commits > 0)
        .filter_map(|c| hythe_git::noreply_login(&c.email))
        .collect();
    let mut found = Vec::new();
    for word in text.split_whitespace() {
        let Some(name) = word.strip_prefix('@') else { continue };
        let name = name.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-'));
        if !name.is_empty() {
            if let Some(login) = eligible.iter().find(|login| login.eq_ignore_ascii_case(name)) {
                if !found.iter().any(|seen: &String| seen.eq_ignore_ascii_case(login)) {
                    found.push(login.clone());
                }
            }
        }
    }
    found
}

/// The GitHub contributors who match the unfinished `@word` in a code-thread composer.
fn person_mention_matches(input: &str, members: &[crate::Member]) -> Vec<String> {
    let Some(tok) = input.rsplit(char::is_whitespace).next() else { return Vec::new() };
    let Some(prefix) = tok.strip_prefix('@') else { return Vec::new() };
    let prefix = prefix.to_ascii_lowercase();
    let mut matches = Vec::new();
    for member in members.iter().filter(|m| m.commits > 0) {
        let Some(login) = member.login.as_deref().filter(|l| hythe_git::is_github_login(l)) else { continue };
        if login.to_ascii_lowercase().starts_with(&prefix)
            && !login.eq_ignore_ascii_case(&prefix)
            && !matches.iter().any(|seen: &String| seen.eq_ignore_ascii_case(login))
        {
            matches.push(login.to_string());
        }
    }
    matches
}

/// `input` with its unfinished `@word` replaced by `@name `.
pub fn complete_mention(input: &str, name: &str) -> String {
    let cut = input.rfind('@').unwrap_or(input.len());
    format!("{}@{name} ", &input[..cut])
}

/// What an agent is told about the others, once, when it joins a thread.
pub fn preamble(me: &AgentDef, thread: &str, known: &[AgentDef]) -> String {
    let others: Vec<String> = known.iter().filter(|a| a.name != me.name).map(|a| format!("@{}", a.name)).collect();
    format!(
        "You are `{name}`, an AI agent working inside Hythe, a code editor, on thread {thread}. \
People and other AI agents ({others}) share this repository and this thread.\n\
\n\
You can work with them using the `hythe-agent` command in your shell:\n\
  hythe-agent notes                       read notes other agents left (do this before starting)\n\
  hythe-agent note <topic> <text>         leave a durable note for the next agent, like a README (decisions, gotchas, status)\n\
  hythe-agent say <agent> <message>       ask another agent for something; it will be started to read it\n\
  hythe-agent inbox                       see messages sent to you\n\
  hythe-agent read                        recent messages in this thread\n\
\n\
Message another agent only when you genuinely need its help or want it to review your work; \
be specific, say what you changed and which files. Agents hand work to each other at most {hops} times \
before waiting for a person, so do not start long back-and-forth. Leave a note when you finish something \
others will build on. Your final answer is shown to the person.\n\n",
        name = me.name,
        others = if others.is_empty() { "none right now".to_string() } else { others.join(", ") },
        hops = MAX_HOPS,
    )
}

fn line(who: &str, to: &[String], text: &str) -> String {
    let to = if to.is_empty() { String::new() } else { format!(" -> {}", to.join(",")) };
    format!("{who}{to}: {}", text.trim())
}

pub struct AiThread {
    /// The project the thread belongs to.
    pub root: PathBuf,
    pub title: String,
    /// Id in the shared thread store, once something was sent.
    pub id: Option<String>,
    /// Each agent's own session id, once it has replied.
    pub sessions: HashMap<String, String>,
    pub turns: Vec<Turn>,
    /// The agent working right now.
    pub running: Option<String>,
    pub input: String,
    /// Agent-to-agent steps since a person last wrote.
    pub hops: u32,
    /// Store events already shown.
    pub seen: HashSet<String>,
    /// When the running agent began, for the progress line.
    pub started: Option<std::time::Instant>,
}

impl AiThread {
    pub fn busy(&self) -> bool {
        self.running.is_some()
    }
}

pub struct Turn {
    /// Who wrote it: `None` is you; otherwise an agent's or another person's name.
    pub who: Option<String>,
    /// Who it was addressed to.
    pub to: Vec<String>,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum AiMsg {
    New,
    Select(usize),
    /// Close the conversation view while keeping the saved thread in the list.
    Close(usize),
    Input(String),
    Send,
    /// Remove a thread for everyone.
    Delete(usize),
    /// An agent finished a step in thread `n`.
    Done(usize, Box<Done>),
    /// Threads read from the repository (project folder, events, your name).
    Loaded(PathBuf, Result<Vec<hythe_git::threads::Event>, String>, String),
}

/// What happened during one agent step, worked out off the UI thread.
#[derive(Debug, Clone)]
pub struct Done {
    pub agent: String,
    pub thread: Option<String>,
    /// (reply, session id), or why it could not.
    pub result: Result<(String, Option<String>), String>,
    /// Thread messages not shown yet, oldest first (includes the agent's own reply).
    pub events: Vec<hythe_git::threads::Event>,
    /// An agent with messages waiting, and those messages.
    pub next: Option<(String, Vec<hythe_git::threads::Event>)>,
}

/// Everything `run` needs to start an agent.
pub struct Ctx {
    pub agent: AgentDef,
    pub thread: String,
    pub known: Vec<AgentDef>,
    /// Earlier messages, for an agent that has no session yet.
    pub history: String,
}

/// Where `hythe-agent` is: next to this program.
fn tools_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("HYTHE_TOOLS_DIR") {
        return Some(PathBuf::from(d));
    }
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

/// Run an agent in `root`, continuing `session` if there is one.
pub fn run(root: &Path, prompt: &str, session: Option<&str>, ctx: &Ctx) -> Result<(String, Option<String>), String> {
    let override_cmd = std::env::var("HYTHE_AGENT_CMD").ok();
    let plain = ctx.agent.plain.clone();
    let program = override_cmd.clone().or_else(|| plain.clone()).unwrap_or_else(|| "claude".into());
    let is_claude = override_cmd.is_none() && plain.is_none();
    let mut args: Vec<String> = Vec::new();
    if is_claude {
        args.extend(["-p", "--output-format", "json", "--permission-mode", "acceptEdits"].map(String::from));
        // Agents may run exactly one shell command: the one that talks to the others.
        args.extend(["--allowedTools".into(), "Bash(hythe-agent:*)".into()]);
        if let Some(m) = &ctx.agent.model {
            args.extend(["--model".into(), m.clone()]);
        }
        // Only ever pass back an id Claude gave us (hex and dashes).
        if let Some(s) = session.filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')) {
            args.extend(["--resume".into(), s.into()]);
        }
    } else if override_cmd.is_some() {
        args.extend(["-p", "--output-format", "json", "--permission-mode", "acceptEdits"].map(String::from));
    }
    // The whole prompt, with the introduction when the agent is new to the thread.
    let full = if session.is_none() {
        format!("{}{}{prompt}", preamble(&ctx.agent, &ctx.thread, &ctx.known), ctx.history)
    } else {
        prompt.to_string()
    };
    let in_args = plain.as_deref().is_some_and(|p| p.contains("{prompt}")) && override_cmd.is_none();
    // npm installs agents as .cmd shims, which only cmd.exe can start.
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        if in_args {
            // The message travels in an environment variable and is expanded *after* cmd has
            // parsed the line (`!VAR!`), so nothing in it can be read as a command.
            let line = program.replace("{prompt}", "\"!HYTHE_PROMPT!\"");
            c.raw_arg(format!("/V:ON /C \"{line}\""));
            c.env("HYTHE_PROMPT", full.replace(['\r', '\n'], " ").replace('"', "'"));
        } else {
            c.arg("/C").arg(&program);
        }
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        // A plain agent may be "codex exec -": the first word is the program.
        let mut words = program.split_whitespace();
        let mut c = Command::new(words.next().unwrap_or("claude"));
        for w in words {
            if w == "{prompt}" {
                c.arg(&full);
            } else {
                c.arg(w);
            }
        }
        c
    };
    cmd.args(&args).current_dir(root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env("HYTHE_AGENT_NAME", &ctx.agent.name)
        .env("HYTHE_THREAD", &ctx.thread)
        .env("HYTHE_AGENTS", ctx.known.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(","));
    if let Some(dir) = tools_dir() {
        let mut paths = vec![dir];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start {program}: {e}"))?;
    // Claude's prompt goes on stdin, never on the command line.
    if let Some(mut pipe) = child.stdin.take() {
        if in_args {
            drop(pipe);
        } else {
            std::thread::spawn(move || {
                let _ = pipe.write_all(full.as_bytes());
            });
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !is_claude && override_cmd.is_none() {
        // Another CLI: whatever it printed is the answer.
        let text = stdout.trim().to_string();
        return if out.status.success() && !text.is_empty() {
            Ok((text, None))
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(err.trim().lines().next().unwrap_or("no reply").to_string())
        };
    }
    match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        Ok(v) => {
            let result = v.get("result").and_then(|r| r.as_str()).unwrap_or("").to_string();
            let session = v.get("session_id").and_then(|s| s.as_str()).map(str::to_string);
            if v.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false) {
                Err(if result.is_empty() { "the agent reported an error".into() } else { result })
            } else {
                Ok((result, session))
            }
        }
        Err(_) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let why = if err.trim().is_empty() { stdout.trim().to_string() } else { err.trim().to_string() };
            Err(why.lines().next().unwrap_or("no reply").to_string())
        }
    }
}

/// One agent step, start to finish, off the UI thread: record what was said, run
/// the agent, record its answer, then see what everyone else said meanwhile and
/// who now has mail.
#[allow(clippy::too_many_arguments)]
fn step(
    root: PathBuf,
    title: String,
    thread: Option<String>,
    agent: AgentDef,
    session: Option<String>,
    said: Option<String>,
    deliver: Vec<hythe_git::threads::Event>,
    seen: HashSet<String>,
    mirror: bool,
) -> Done {
    use hythe_git::threads::Post;
    let known = agents();
    let repo = hythe_git::Repo::open(&root);
    let mut thread = thread;
    if thread.is_none() {
        thread = repo.as_ref().and_then(|r| r.thread_new(&title).ok());
    }
    let tid = thread.clone().unwrap_or_default();
    let mut seen = seen;
    if let (true, Some(r)) = (mirror, &repo) {
        // The team chat shows only what is new from here, never old messages again.
        let all = r.thread_events().unwrap_or_default();
        if !all.iter().any(|e| e.thread == tid) {
            let _ = r.thread_post(&Post { thread: &tid, kind: Some(hythe_git::threads::Kind::Rename), body: "Team chat", ..Default::default() });
        }
        seen.extend(all.iter().filter(|e| e.thread == tid).map(|e| e.id.clone()));
    }
    // Earlier messages, for an agent that has not been in this thread yet.
    let history = match (&repo, &thread, &session) {
        (Some(r), Some(t), None) => {
            let msgs = r.thread_messages(t).unwrap_or_default();
            let lines: Vec<String> = msgs[msgs.len().saturating_sub(12)..].iter().map(|m| line(&m.author, &m.to, &m.body)).collect();
            if lines.is_empty() {
                String::new()
            } else {
                format!("Earlier in this thread:\n{}\n\n", lines.join("\n"))
            }
        }
        _ => String::new(),
    };
    let mut prompt = String::new();
    let mut mine: HashSet<String> = seen;
    if let (Some(r), Some(text)) = (&repo, &said) {
        let mut recipients = vec![agent.name.clone()];
        recipients.extend(person_mentions(text, r));
        if let Ok(id) = r.thread_post(&Post { thread: &tid, to: &recipients, body: text, ..Default::default() }) {
            // It is handed over in the prompt below, so it must not be delivered again.
            let _ = r.thread_ack(&tid, &agent.name, std::slice::from_ref(&id));
            mine.insert(id);
        }
    }
    if let Some(text) = &said {
        prompt = text.clone();
    }
    if !deliver.is_empty() {
        let mut p = String::from("You have new messages from other agents:\n\n");
        for m in &deliver {
            p.push_str(&format!("[{}]: {}\n\n", m.author, m.body.trim()));
        }
        p.push_str("Do the work they ask. To answer them, run `hythe-agent say <name> <message>`; your final answer is shown to the person.");
        if let Some(r) = &repo {
            let ids: Vec<String> = deliver.iter().map(|m| m.id.clone()).collect();
            let _ = r.thread_ack(&tid, &agent.name, &ids);
        }
        prompt = p;
    }
    let ctx = Ctx { agent: agent.clone(), thread: tid.clone(), known: known.clone(), history };
    let result = run(&root, &prompt, session.as_deref(), &ctx);
    if let (Some(r), Ok((reply, _))) = (&repo, &result) {
        if !reply.trim().is_empty() {
            let _ = r.thread_post(&Post { thread: &tid, agent: Some(&agent.name), body: reply, ..Default::default() });
        }
    }
    // What happened in the thread that the window has not shown yet, and who has mail.
    let mut events = Vec::new();
    let mut next = None;
    if let Some(r) = &repo {
        let all = r.thread_events().unwrap_or_default();
        events = hythe_git::threads::visible_messages(&all, &tid).into_iter().filter(|e| !mine.contains(&e.id)).collect();
        for a in &known {
            let mail: Vec<_> = hythe_git::threads::inbox(&all, &a.name).into_iter().filter(|m| m.thread == tid).collect();
            if !mail.is_empty() && a.name != agent.name {
                next = Some((a.name.clone(), mail));
                break;
            }
        }
    }
    // In the team chat, what agents say goes into the chat itself, where everyone sees it.
    if let (true, Some(r)) = (mirror, &repo) {
        for e in events.iter().filter(|e| e.agent.is_some()) {
            let who = e.agent.clone().unwrap_or_default();
            let body = if e.to.is_empty() { e.body.clone() } else { format!("{} {}", e.to.iter().map(|t| format!("@{t}")).collect::<Vec<_>>().join(" "), e.body.trim()) };
            let _ = r.chat_post_as(Some(&who), &body, &[], None, None);
        }
        if let (Err(e), true) = (&result, events.is_empty()) {
            let _ = r.chat_post_as(Some("hythe"), &format!("Couldn't reach {}: {e}", agent.name), &[], None, None);
        }
        let _ = r.chat_sync();
    }
    Done { agent: agent.name, thread, result, events, next }
}

impl App {
    /// The thread showing in the thread column, if any.
    pub(crate) fn ai_thread(&self) -> Option<&AiThread> {
        let root = self.root.as_ref()?;
        self.ai_active.and_then(|i| self.ai.get(i)).filter(|t| t.root == root.path)
    }

    /// Suggestions under the message box while an `@mention` is being typed.
    pub(crate) fn mention_strip<'a>(&self, input: &str, pick: impl Fn(String) -> Message) -> Element<'a, Message> {
        let found = mention_matches(input, &agents());
        if found.is_empty() {
            return iced::widget::space::vertical().height(Length::Fixed(0.0)).into();
        }
        let mut chips = row![text("Mention").size(11).color(theme::TEXT_FAINT)].spacing(6).align_y(Alignment::Center);
        for a in found.into_iter().take(8) {
            chips = chips.push(
                button(text(format!("@{}", a.name)).size(12).color(theme::ACCENT))
                    .padding([2, 8])
                    .style(theme::flat(false))
                    .on_press(pick(complete_mention(input, &a.name))),
            );
        }
        container(chips).clip(true).into()
    }

    /// Suggestions for AI agents and eligible GitHub contributors in a code thread.
    fn code_thread_mention_strip<'a>(&'a self, input: &str) -> Element<'a, Message> {
        let agents = mention_matches(input, &agents());
        let people = person_mention_matches(input, &self.members);
        if agents.is_empty() && people.is_empty() {
            return iced::widget::space::vertical().height(Length::Fixed(0.0)).into();
        }
        let mut chips = row![text("Mention").size(11).color(theme::TEXT_FAINT)].spacing(6).align_y(Alignment::Center);
        let agent_count = agents.len().min(8);
        for a in agents.into_iter().take(8) {
            chips = chips.push(
                button(text(format!("@{}", a.name)).size(12).color(theme::ACCENT))
                    .padding([2, 8])
                    .style(theme::flat(false))
                    .on_press(Message::Ai(AiMsg::Input(complete_mention(input, &a.name)))),
            );
        }
        let remaining = 8usize.saturating_sub(agent_count);
        for login in people.into_iter().take(remaining) {
            chips = chips.push(
                button(text(format!("@{login}")).size(12).color(theme::ACCENT))
                    .padding([2, 8])
                    .style(theme::flat(false))
                    .on_press(Message::Ai(AiMsg::Input(complete_mention(input, &login)))),
            );
        }
        container(chips).clip(true).into()
    }

    /// Start an agent step in thread `i`.
    fn ai_step(&mut self, i: usize, agent: String, said: Option<String>, deliver: Vec<hythe_git::threads::Event>) -> Task<Message> {
        let known = agents();
        let Some(def) = known.iter().find(|a| a.name == agent).cloned() else { return Task::none() };
        let Some(t) = self.ai.get_mut(i) else { return Task::none() };
        t.running = Some(agent.clone());
        t.started = Some(std::time::Instant::now());
        let (root, title, id, seen) = (t.root.clone(), t.title.clone(), t.id.clone(), t.seen.clone());
        let session = t.sessions.get(&agent).cloned();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || step(root, title, id, def, session, said, deliver, seen, false))
                    .await
                    .unwrap_or_else(|e| Done { agent, thread: None, result: Err(e.to_string()), events: Vec::new(), next: None })
            },
            move |d| Message::Ai(AiMsg::Done(i, Box::new(d))),
        )
    }

    /// Run an agent for the team chat: its answer and anything it says to the others land in the chat.
    pub(crate) fn chat_agent_step(&mut self, agent: String, said: Option<String>, deliver: Vec<hythe_git::threads::Event>) -> Task<Message> {
        let known = agents();
        let Some(def) = known.iter().find(|a| a.name == agent).cloned() else { return Task::none() };
        let Some(root) = self.repo.as_ref().map(|r| r.root().to_path_buf()) else { return Task::none() };
        let session = self.chat.sessions.get(&agent).cloned();
        self.chat.working.insert(agent.clone(), std::time::Instant::now());
        self.status = format!("{agent} is working…");
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || step(root, "Team chat".into(), Some(TEAM_THREAD.into()), def, session, said, deliver, HashSet::new(), true))
                    .await
                    .unwrap_or_else(|e| Done { agent, thread: None, result: Err(e.to_string()), events: Vec::new(), next: None })
            },
            |d| Message::Chat(crate::chat::ChatMsg::AgentDone(Box::new(d))),
        )
    }

    /// An agent finished a step in the team chat: remember its session, then hand on any
    /// messages it sent to other agents (up to [`MAX_HOPS`] before waiting for a person).
    pub(crate) fn chat_agent_done(&mut self, done: Done) -> Task<Message> {
        self.chat.working.remove(&done.agent);
        if let Ok((_, Some(s))) = &done.result {
            self.chat.sessions.insert(done.agent.clone(), s.clone());
        }
        if self.chat.working.is_empty() {
            self.status = "Agents finished".into();
        }
        self.refresh_git();
        let mut tasks = vec![self.chat_load()];
        if let Some((agent, mail)) = done.next {
            if self.chat.hops >= MAX_HOPS {
                if let Some(repo) = self.repo.clone() {
                    let note = format!("Agents handed work to each other {MAX_HOPS} times, so I've paused. @{agent} has messages waiting; send a message to continue.");
                    tasks.push(Task::perform(
                        async move { tokio::task::spawn_blocking(move || repo.chat_post_as(Some("hythe"), &note, &[], None, None)).await.ok() },
                        |_| Message::Noop,
                    ));
                }
            } else {
                self.chat.hops += 1;
                tasks.push(self.chat_agent_step(agent, None, mail));
            }
        }
        Task::batch(tasks)
    }

    /// Read the repository's saved threads (once per repository).
    pub(crate) fn ai_load_task(&mut self) -> Task<Message> {
        let Some(repo) = self.repo.clone() else { return Task::none() };
        if self.ai_loaded.as_deref() == Some(repo.root()) {
            return Task::none();
        }
        self.ai_loaded = Some(repo.root().to_path_buf());
        let root = self.root.as_ref().map(|r| r.path.clone()).unwrap_or_else(|| repo.root().to_path_buf());
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let me = repo.chat_identity().0;
                    (root, repo.thread_events(), me)
                })
                .await
                .unwrap_or_else(|e| (PathBuf::new(), Err(e.to_string()), String::new()))
            },
            |(root, events, me)| Message::Ai(AiMsg::Loaded(root, events, me)),
        )
    }

    pub(crate) fn ai_update(&mut self, msg: AiMsg) -> Task<Message> {
        match msg {
            AiMsg::New => {
                self.thread_menu = false;
                let Some(root) = self.root.as_ref().map(|r| r.path.clone()) else { return Task::none() };
                self.ai.push(AiThread {
                    root,
                    title: "New thread".into(),
                    id: None,
                    sessions: HashMap::new(),
                    turns: Vec::new(),
                    running: None,
                    input: String::new(),
                    hops: 0,
                    seen: HashSet::new(),
                    started: None,
                });
                self.ai_active = Some(self.ai.len() - 1);
                self.show_term = true;
                self.focus_term = false;
            }
            AiMsg::Select(i) => {
                if i < self.ai.len() {
                    self.thread_menu = false;
                    self.ai_active = Some(i);
                    self.show_term = true;
                    self.focus_term = false;
                }
            }
            AiMsg::Close(i) => {
                if self.ai_active == Some(i) {
                    self.ai_active = None;
                    self.agent_menu = false;
                    self.thread_menu = false;
                    self.focus_term = false;
                    self.status = "Thread closed".into();
                }
            }
            AiMsg::Input(s) => {
                if let Some(t) = self.ai_active.and_then(|i| self.ai.get_mut(i)) {
                    t.input = s;
                }
            }
            AiMsg::Send => {
                let Some(i) = self.ai_active else { return Task::none() };
                let Some(t) = self.ai.get_mut(i) else { return Task::none() };
                let prompt = t.input.trim().to_string();
                if prompt.is_empty() || t.busy() {
                    return Task::none();
                }
                if t.turns.is_empty() {
                    t.title = crate::chat::excerpt(&prompt);
                }
                let agent = route(&prompt, &agents());
                t.turns.push(Turn { who: None, to: vec![agent.clone()], text: prompt.clone() });
                t.input.clear();
                t.hops = 0;
                return self.ai_step(i, agent, Some(prompt), Vec::new());
            }
            AiMsg::Delete(i) => {
                if i >= self.ai.len() {
                    return Task::none();
                }
                let t = self.ai.remove(i);
                self.ai_active = match self.ai_active {
                    Some(a) if a == i => None,
                    Some(a) if a > i => Some(a - 1),
                    other => other,
                };
                self.status = "Thread deleted".into();
                if let (Some(id), Some(repo)) = (t.id, self.repo.clone()) {
                    return Task::perform(
                        async move { tokio::task::spawn_blocking(move || repo.thread_delete(&id)).await.ok() },
                        |_| Message::Noop,
                    );
                }
            }
            AiMsg::Done(i, done) => {
                let done = *done;
                let mut again = Task::none();
                let mut handoff = None;
                if let Some(t) = self.ai.get_mut(i) {
                    t.running = None;
                    t.started = None;
                    if done.thread.is_some() {
                        t.id = done.thread.clone();
                    }
                    // The agent's reply, things agents said to each other, and other voices, in order.
                    let mut shown = 0;
                    for e in &done.events {
                        if t.seen.insert(e.id.clone()) {
                            shown += 1;
                            t.turns.push(Turn { who: Some(e.agent.clone().unwrap_or_else(|| e.author.clone())), to: e.to.clone(), text: e.body.clone() });
                        }
                    }
                    match &done.result {
                        Ok((reply, session)) => {
                            if let Some(s) = session {
                                t.sessions.insert(done.agent.clone(), s.clone());
                            }
                            // Without a saved thread the reply still has to show.
                            if shown == 0 && !reply.trim().is_empty() {
                                t.turns.push(Turn { who: Some(done.agent.clone()), to: Vec::new(), text: reply.clone() });
                            }
                        }
                        Err(e) => t.turns.push(Turn { who: Some(done.agent.clone()), to: Vec::new(), text: format!("Couldn't reach {}: {e}", done.agent) }),
                    }
                    if let Some((agent, mail)) = done.next {
                        if t.hops >= MAX_HOPS {
                            t.turns.push(Turn {
                                who: Some("hythe".into()),
                                to: Vec::new(),
                                text: format!("Agents handed work to each other {MAX_HOPS} times, so I've paused. {agent} has messages waiting; send a message to continue."),
                            });
                        } else {
                            t.hops += 1;
                            handoff = Some((agent, mail));
                        }
                    }
                }
                if let Some((agent, mail)) = handoff {
                    again = self.ai_step(i, agent, None, mail);
                }
                // An agent may have edited files: bring the Changes tab and open files up to date.
                self.refresh_git();
                return again;
            }
            AiMsg::Loaded(root, events, me) => {
                let Ok(all) = events else { return Task::none() };
                for info in hythe_git::threads::summarize(&all).into_iter().filter(|t| !t.archived && t.id != TEAM_THREAD) {
                    if self.ai.iter().any(|t| t.id.as_deref() == Some(info.id.as_str())) {
                        continue;
                    }
                    let msgs = hythe_git::threads::visible_messages(&all, &info.id);
                    let mut thread = AiThread {
                        root: root.clone(),
                        title: info.title.clone(),
                        id: Some(info.id.clone()),
                        sessions: HashMap::new(),
                        turns: Vec::new(),
                        running: None,
                        input: String::new(),
                        hops: 0,
                        seen: all.iter().filter(|e| e.thread == info.id).map(|e| e.id.clone()).collect(),
                        started: None,
                    };
                    for m in msgs {
                        let mine = m.agent.is_none() && m.author == me;
                        let who = if mine { None } else { Some(m.agent.clone().unwrap_or_else(|| m.author.clone())) };
                        thread.turns.push(Turn { who, to: m.to.clone(), text: m.body.clone() });
                    }
                    self.ai.push(thread);
                }
            }
        }
        Task::none()
    }

    /// The conversation: your messages and Claude's, code blocks as cards, and a
    /// frameless box at the bottom to ask for the next change.
    pub(crate) fn ai_view<'a>(&'a self, t: &'a AiThread) -> Element<'a, Message> {
        let mut list = column![].spacing(20).padding(14);
        if t.turns.is_empty() {
            list = list.push(
                text("Ask Claude to explain or change something in this project. Its edits show up in the Changes tab.")
                    .size(13)
                    .color(theme::TEXT_FAINT),
            );
        }
        for turn in &t.turns {
            let face = match &turn.who {
                None => self.my_face(),
                Some(who) => agent_face(&hythe_git::threads::clean_name(who), 22.0),
            };
            let mut body = column![].spacing(8);
            for part in crate::chat::split_code(&turn.text) {
                body = body.push(match part {
                    crate::chat::Part::Text(s) => text(s).size(14).line_height(1.45).into(),
                    crate::chat::Part::Code { info, lines } => crate::chat::code_card(info, lines),
                });
            }
            let body: Element<'a, Message> = match &turn.who {
                Some(who) => {
                    let to = if turn.to.is_empty() { String::new() } else { format!("  ->  {}", turn.to.join(", ")) };
                    column![text(format!("{who}{to}")).size(11).color(theme::TEXT_FAINT), body].spacing(4).into()
                }
                None => body.into(),
            };
            list = list.push(row![face, container(body).width(Length::Fill)].spacing(12));
        }
        if let (Some(who), Some(since)) = (&t.running, t.started) {
            list = list.push(working_row(who, since));
        }
        let can_send = !t.busy() && !t.input.trim().is_empty();
        let composer = row![
            self.my_face(),
            text_input("Ask Claude to change something, or @opus, @fable…", &t.input)
                .on_input(|s| Message::Ai(AiMsg::Input(s)))
                .on_submit(Message::Ai(AiMsg::Send))
                .padding([4, 4])
                .size(14)
                .style(theme::bare),
            button(icon(Icon::Send, 13.0, if can_send { theme::ACCENT } else { theme::TEXT_FAINT }))
                .padding(3)
                .style(theme::flat(false))
                .on_press_maybe(can_send.then_some(Message::Ai(AiMsg::Send))),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        column![
            crate::view::vscroll(list).anchor_bottom().width(Length::Fill).height(Length::Fill),
            container(self.code_thread_mention_strip(&t.input)).padding(Padding { top: 0.0, right: 14.0, bottom: 0.0, left: 14.0 }),
            container(composer).padding(Padding { top: 10.0, right: 14.0, bottom: 10.0, left: 14.0 }),
        ]
        .into()
    }
}

/// The "agent is working" line, like Claude Code's: a rotating verb, moving dots and the seconds so far.
pub fn working_row<'a>(who: &str, since: std::time::Instant) -> Element<'a, Message> {
    const VERBS: [&str; 6] = ["Thinking", "Reading the code", "Working", "Pondering", "Writing", "Checking"];
    let ms = since.elapsed().as_millis() as u64;
    let secs = ms / 1000;
    let verb = VERBS[((secs / 6) as usize) % VERBS.len()];
    let dots = ".".repeat(((ms / 350) % 4) as usize);
    let time = if secs >= 60 { format!("{}m {}s", secs / 60, secs % 60) } else { format!("{secs}s") };
    row![
        agent_face(who, 22.0),
        column![
            text(format!("{who} · {verb}{dots}")).size(13).color(theme::TEXT),
            text(format!("{time} so far")).size(11).color(theme::TEXT_FAINT),
        ]
        .spacing(1),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .into()
}

/// Brand colour of each agent (the sparkle and the ring around its picture).
pub fn brand(name: &str) -> Color {
    match name {
        "claude" => Color::from_rgb8(0xd9, 0x77, 0x57),
        "fable" => Color::from_rgb8(0xc7, 0x7d, 0xff),
        "opus" => Color::from_rgb8(0xe0, 0x8a, 0x5c),
        "sonnet" => Color::from_rgb8(0xe6, 0xb0, 0x7a),
        "haiku" => Color::from_rgb8(0xf0, 0xd0, 0x9a),
        "copilot" => Color::from_rgb8(0x8a, 0x6c, 0xf0),
        "codex" => Color::from_rgb8(0x10, 0xa3, 0x7f),
        "gemini" => Color::from_rgb8(0x6a, 0x9c, 0xff),
        "cursor" => Color::from_rgb8(0xe8, 0xe8, 0xe8),
        "aider" => Color::from_rgb8(0x4c, 0xc0, 0x4c),
        "opencode" => Color::from_rgb8(0xf2, 0xc0, 0x4a),
        "qwen" => Color::from_rgb8(0x7a, 0x5b, 0xf2),
        "amp" => Color::from_rgb8(0xf0, 0x5a, 0x5a),
        "goose" => Color::from_rgb8(0x9a, 0xd0, 0xf0),
        "crush" => Color::from_rgb8(0xf0, 0x6a, 0xb4),
        "hythe" => theme::ACCENT,
        _ => theme::TEXT_DIM,
    }
}

/// Is `name` an agent handle (so its messages get an agent's picture)?
pub fn is_agent(name: &str) -> bool {
    name == "hythe" || agents().iter().any(|a| a.name == name)
}

/// Where to look for logo files: `assets/agents/<name>.svg`, next to the program or the project.
fn logo_dir() -> Option<&'static PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        let mut candidates = vec![PathBuf::from("assets/agents")];
        if let Some(d) = exe.as_deref().and_then(Path::parent) {
            candidates.push(d.join("assets/agents"));
            candidates.push(d.join("../../assets/agents"));
        }
        candidates.into_iter().find(|p| p.is_dir())
    })
    .as_ref()
}

/// An agent's picture: its own logo if `assets/agents/<name>.svg` exists, otherwise a disc
/// in its brand colour with the Claude sparkle for the Claude family or its initial.
pub fn agent_face<'a>(name: &str, size: f32) -> Element<'a, Message> {
    let color = brand(name);
    let file = logo_dir().map(|d| d.join(format!("{name}.svg"))).filter(|p| p.is_file());
    let inner: Element<'a, Message> = match file {
        Some(path) => iced::widget::svg(iced::widget::svg::Handle::from_path(path))
            .width(Length::Fixed(size * 0.62))
            .height(Length::Fixed(size * 0.62))
            .into(),
        None if matches!(name, "claude" | "fable" | "opus" | "sonnet" | "haiku") => icon(Icon::Sparkle, size * 0.6, color).into(),
        None => text(name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into()))
            .size(size * 0.52)
            .color(color)
            .into(),
    };
    container(inner)
        .center(Length::Fixed(size))
        .style(move |_: &Theme| container::Style {
            background: Some(theme::CARD_BG.into()),
            border: iced::Border { radius: (size / 2.0).into(), color, width: 1.0 },
            ..Default::default()
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done_seen(msgs: &[hythe_git::threads::Event]) -> HashSet<String> {
        msgs.iter().map(|m| m.id.clone()).collect()
    }

    #[test]
    fn extra_agents_can_be_added_and_mentioned() {
        std::env::set_var("HYTHE_EXTRA_AGENTS", "copilot=copilot -p {prompt},mybot=mybot --stdin");
        let known = agents();
        std::env::remove_var("HYTHE_EXTRA_AGENTS");
        let c = known.iter().find(|a| a.name == "copilot").expect("copilot is available");
        assert!(c.plain.as_deref().is_some_and(|p| p.starts_with("copilot ") && p.contains("{prompt}")));
        assert_eq!(mentions("@copilot and @mybot and @opus, plus @nobody", &known), vec!["copilot", "mybot", "opus"]);
    }

    #[test]
    fn typing_an_at_sign_suggests_agents() {
        let known = agents();
        let names = |s: &str| mention_matches(s, &known).into_iter().map(|a| a.name).collect::<Vec<_>>();
        assert!(names("hello @").len() >= 5, "a bare @ lists everyone");
        assert_eq!(names("ask @op"), vec!["opus"]);
        assert_eq!(names("ask @opus"), Vec::<String>::new(), "a finished mention needs no suggestion");
        assert!(names("no at sign").is_empty());
        assert!(names("done @opus ").is_empty());
        assert_eq!(complete_mention("ask @op", "opus"), "ask @opus ");
        assert_eq!(complete_mention("@", "claude"), "@claude ");
    }

    #[test]
    fn every_agent_has_a_distinct_brand_colour() {
        for name in ["claude", "fable", "opus", "sonnet", "haiku", "copilot", "codex", "gemini", "cursor", "aider", "opencode", "qwen", "amp", "goose", "crush"] {
            assert_ne!(brand(name), theme::TEXT_DIM, "{name} has no brand colour");
        }
        assert!(is_agent("opus") && is_agent("hythe") && !is_agent("alice"));
    }

    #[test]
    fn asking_for_agents_is_cheap_enough_to_do_every_frame() {
        let _ = agents(); // the first call looks at PATH
        let t = std::time::Instant::now();
        for _ in 0..200 {
            let _ = agents();
        }
        assert!(t.elapsed() < std::time::Duration::from_millis(500), "agents() is slow: {:?}", t.elapsed());
    }

    /// Live check against a real agent CLI: `cargo test live_agent -- --ignored --nocapture`
    /// (set LIVE_AGENT=copilot). Uses a little of that agent's quota.
    #[test]
    #[ignore]
    fn live_agent() {
        let name = std::env::var("LIVE_AGENT").unwrap_or_else(|_| "copilot".into());
        let def = agents().into_iter().find(|a| a.name == name).expect("that agent is not installed");
        let dir = std::env::temp_dir().join(format!("hythe-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Tester"]);
        git(&["config", "user.email", "t@example.com"]);
        let tools = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("debug");
        std::env::set_var("HYTHE_TOOLS_DIR", tools);
        let done = step(dir.clone(), "Live".into(), None, def, None, Some(std::env::var("LIVE_PROMPT").unwrap_or_else(|_| format!("@{name} reply with exactly the word PONG"))), Vec::new(), HashSet::new(), false);
        eprintln!("RESULT: {:?}", done.result);
        eprintln!("NEXT: {:?}", done.next.as_ref().map(|(a, m)| (a.clone(), m.iter().map(|e| e.body.clone()).collect::<Vec<_>>())));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(done.result.is_ok());
    }

    #[test]
    fn mentions_pick_the_agent() {
        let known = agents();
        assert_eq!(route("@opus can you review this?", &known), "opus");
        assert_eq!(route("hey @Fable, look", &known), "fable");
        assert_eq!(route("no mention", &known), "claude");
        assert_eq!(route("@nobody hi", &known), "claude");
    }

    #[test]
    fn preamble_tells_agents_how_to_reach_the_others() {
        let known = agents();
        let me = known.iter().find(|a| a.name == "fable").unwrap();
        let p = preamble(me, "t-1", &known);
        assert!(p.contains("You are `fable`"));
        assert!(p.contains("@opus") && !p.contains("@fable,") && p.contains("hythe-agent say"));
        assert!(p.contains("hythe-agent note") && p.contains("hythe-agent notes"));
    }

    /// A stand-in agent that echoes who it is, the thread, and what it was told.
    #[test]
    fn a_step_runs_the_agent_with_its_identity_and_records_both_sides() {
        let dir = std::env::temp_dir().join(format!("hythe-ai-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
            assert!(o.status.success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Tester"]);
        git(&["config", "user.email", "t@example.com"]);
        #[cfg(windows)]
        let (script, body) = (dir.join("fake.cmd"), "@echo off\r\nmore >nul\r\nif \"%HYTHE_AGENT_NAME%\"==\"fable\" hythe-agent say opus please review lib.rs >nul\r\necho {\"result\":\"I am %HYTHE_AGENT_NAME% in %HYTHE_THREAD%\",\"session_id\":\"abc-123\"}\r\n");
        #[cfg(not(windows))]
        let (script, body) = (dir.join("fake.sh"), "#!/bin/sh\ncat >/dev/null\n[ \"$HYTHE_AGENT_NAME\" = fable ] && hythe-agent say opus please review lib.rs >/dev/null\necho\"{\\\"result\\\":\\\"I am $HYTHE_AGENT_NAME in $HYTHE_THREAD\\\",\\\"session_id\\\":\\\"abc-123\\\"}\"\n");
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("HYTHE_AGENT_CMD", &script);
        // Where the real `hythe-agent` binary was built.
        let tools = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("debug");
        std::env::set_var("HYTHE_TOOLS_DIR", std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).map(|d| d.join("debug")).unwrap_or(tools));

        let def = agents().into_iter().find(|a| a.name == "opus").unwrap();
        let done = step(dir.clone(), "Review".into(), None, def, None, Some("@opus please review".into()), Vec::new(), HashSet::new(), false);

        let thread = done.thread.clone().expect("thread was created");
        let (reply, session) = done.result.clone().unwrap();
        assert_eq!(reply, format!("I am opus in {thread}"));
        assert_eq!(session.as_deref(), Some("abc-123"));
        // The window is told about the agent's reply (not about the message it sent itself).
        assert_eq!(done.events.len(), 1);
        assert_eq!(done.events[0].agent.as_deref(), Some("opus"));
        // Both sides are in the store.
        let repo = hythe_git::Repo::open(&dir).unwrap();
        let msgs = repo.thread_messages(&thread).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].to, vec!["opus"]);
        assert!(done.next.is_none(), "opus did not message anyone");

        // Fable asks Opus for a review from inside its own run, using the real `hythe-agent`.
        let fable = agents().into_iter().find(|a| a.name == "fable").unwrap();
        let done = step(dir.clone(), "Review".into(), Some(thread.clone()), fable, None, Some("@fable ask opus to review".into()), Vec::new(), done_seen(&msgs), false);
        std::env::remove_var("HYTHE_AGENT_CMD");
        std::env::remove_var("HYTHE_TOOLS_DIR");
        let (to, mail) = done.next.clone().expect("fable's message to opus is waiting for opus");
        assert_eq!(to, "opus");
        assert_eq!(mail.len(), 1);
        assert!(mail[0].body.contains("please review lib.rs") && mail[0].agent.as_deref() == Some("fable"), "{:?}", mail[0]);
        // The window also learns that fable spoke to opus.
        assert!(done.events.iter().any(|e| e.to == vec!["opus".to_string()] && e.agent.as_deref() == Some("fable") && e.body.contains("please review")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
