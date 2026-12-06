//! Rove AI's agent loop for Discord, run on this server.
//!
//! The same loop as the app's (desktop/src/wizard-ai/agent.ts): rove.wtf
//! picks the next step (it holds the model key, the system prompt and the
//! tool list, and counts each person's questions), this server performs the
//! tools against the person's own Rove session and sends the results back,
//! until the model answers. One tracker message shows it as it goes: the
//! steps, how long it has been running, Stop, and, for a risky step, Approve
//! and Decline. Stop and the approvals are files under `bot/jobs/`, so a
//! button pressed on any running copy of rove-web reaches the job.
use super::*;
use futures::future::BoxFuture;
use std::sync::atomic::AtomicBool;
use tools::{Risk, ToolRunner};
use ui::Out;

/// Steps (model turns) in one job before it pauses and asks to continue.
pub const MAX_TURNS: usize = 24;
/// The longest a job may run.
pub const MAX_RUNTIME: Duration = Duration::from_secs(30 * 60);
/// How long a risky step waits for Approve.
pub const APPROVAL_WAIT: Duration = Duration::from_secs(180);

/// One step of the loop: rove.wtf's `?action=ask`.
pub trait Asker: Send + Sync {
    fn ask<'a>(&'a self, body: Value) -> BoxFuture<'a, Result<Value, String>>;
    /// Rove AI's learned lessons: rove.wtf's `?action=lessons` (the `learn` tool
    /// runs there, for the same Discord account, as it does from the app).
    fn lessons<'a>(&'a self, _body: Value) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async { Err("Learning isn't available here.".to_owned()) })
    }
}

pub struct HttpAsker {
    pub url: String,
}

impl HttpAsker {
    pub fn from_env() -> Self {
        Self { url: std::env::var("ROVE_AI_URL").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "https://rove.wtf/api/rove".to_owned()) }
    }
}

impl Asker for HttpAsker {
    fn ask<'a>(&'a self, body: Value) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let reply = reqwest::Client::new()
                .post(format!("{}?action=ask", self.url))
                .json(&body)
                .timeout(Duration::from_secs(150))
                .send()
                .await
                .map_err(|_| "Couldn't reach Rove AI. Try again in a minute.".to_owned())?;
            let status = reply.status().as_u16();
            let v: Value = reply.json().await.unwrap_or(Value::Null);
            if (200..300).contains(&status) && v["content"].is_array() {
                return Ok(v);
            }
            Err(v["error"].as_str().map(str::to_owned).unwrap_or_else(|| format!("Rove AI failed ({status}).")))
        })
    }

    fn lessons<'a>(&'a self, body: Value) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let reply = reqwest::Client::new()
                .post(format!("{}?action=lessons", self.url))
                .json(&body)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|_| "Couldn't reach rove.wtf to save the lesson.".to_owned())?;
            let status = reply.status().as_u16();
            let v: Value = reply.json().await.unwrap_or(Value::Null);
            if (200..300).contains(&status) {
                return Ok(v);
            }
            Err(v["error"].as_str().map(str::to_owned).unwrap_or_else(|| format!("Saving the lesson failed ({status}).")))
        })
    }
}

/// How a job ended.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    Answered,
    Stopped,
    Failed(String),
    /// Too many steps: "continue" picks it up.
    Paused,
    Refused,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Running,
    Done,
    Failed,
    Declined,
    Waiting,
}

/// What the tracker message shows.
#[derive(Clone, Debug)]
pub struct Tracker {
    pub job: String,
    pub question: String,
    pub started_ms: u64,
    pub steps: Vec<(String, Mark)>,
    /// The last thing the model said on the way.
    pub thinking: String,
    pub answer: String,
    pub end: Option<End>,
    pub seconds: u64,
}

fn mark(m: &Mark) -> &'static str {
    match m {
        Mark::Running => "▸",
        Mark::Done => "✓",
        Mark::Failed => "✕",
        Mark::Declined => "–",
        Mark::Waiting => "?",
    }
}

impl Tracker {
    fn step_lines(&self, max: usize) -> String {
        let skip = self.steps.len().saturating_sub(max);
        let mut lines: Vec<String> = Vec::new();
        if skip > 0 {
            lines.push(format!("-# …{skip} earlier step{}", if skip == 1 { "" } else { "s" }));
        }
        for (label, m) in &self.steps[skip..] {
            lines.push(match m {
                Mark::Running => format!("{} **{label}**", mark(m)),
                _ => format!("{} {label}", mark(m)),
            });
        }
        lines.join("\n")
    }

    /// The message as it should look now.
    pub fn render(&self) -> Value {
        let question = format!("> {}", ui::plain(&self.question.replace('\n', " "), 180));
        let waiting = self.steps.iter().rposition(|(_, m)| *m == Mark::Waiting);
        match &self.end {
            None => {
                let mut text = question;
                if !self.steps.is_empty() {
                    text.push_str("\n\n");
                    text.push_str(&self.step_lines(12));
                }
                if !self.thinking.is_empty() {
                    text.push_str(&format!("\n\n*{}*", ui::clip(&self.thinking.replace('*', ""), 300)));
                }
                if let Some(n) = waiting {
                    text.push_str(&format!("\n\n**Needs your OK:** {}", self.steps[n].0));
                }
                let mut e = ui::embed(if waiting.is_some() { "Rove AI · waiting for you" } else { "Rove AI · working" }, &text, if waiting.is_some() { BLUE } else { AMBER });
                e["fields"] = json!([
                    {"name": "Started", "value": format!("<t:{}:R>", self.started_ms / 1000), "inline": true},
                    {"name": "Steps", "value": self.steps.len().to_string(), "inline": true},
                ]);
                e["footer"] = json!({"text": "Stop ends it after the current step. It keeps going if you close Discord."});
                let mut buttons = Vec::new();
                if let Some(n) = waiting {
                    buttons.push(ui::button("Approve", format!("ai:ok:{}:{n}", self.job), 3));
                    buttons.push(ui::button("Decline", format!("ai:no:{}:{n}", self.job), 2));
                }
                buttons.push(ui::button("Stop", format!("ai:stop:{}", self.job), 4));
                ui::message(vec![e], vec![ui::row(buttons)])
            }
            Some(end) => {
                let (title, color, body) = match end {
                    End::Answered => ("Rove AI", AMBER, if self.answer.trim().is_empty() { "Done.".to_owned() } else { self.answer.clone() }),
                    End::Stopped => ("Rove AI · stopped", GREY, if self.answer.trim().is_empty() { "Stopped. Nothing after the current step was done.".into() } else { self.answer.clone() }),
                    End::Paused => ("Rove AI · paused", BLUE, format!("{}\n\nThat took a lot of steps, so it paused. Press **Continue** to keep going.", self.answer).trim().to_owned()),
                    End::Refused => ("Rove AI", GREY, "Rove AI won't help with that one.".into()),
                    End::Failed(why) => ("Rove AI · couldn't finish", RED, if self.answer.trim().is_empty() { why.clone() } else { format!("{}\n\n**{}**", self.answer, why) }),
                };
                let mut text = format!("{question}\n\n{}", ui::clip(&body, 3300));
                if !self.steps.is_empty() {
                    text.push_str(&format!("\n\n-# {}", self.steps.iter().rev().take(6).rev().map(|(l, m)| format!("{} {}", mark(m), ui::clip(l, 60))).collect::<Vec<_>>().join("  ·  ")));
                }
                let mut e = ui::embed(title, &text, color);
                e["footer"] = json!({"text": format!("{} step{} · {} s · Rove AI can make mistakes; check what matters", self.steps.len(), if self.steps.len() == 1 { "" } else { "s" }, self.seconds)});
                let mut buttons = vec![];
                if matches!(end, End::Paused | End::Stopped) {
                    buttons.push(ui::button("Continue", format!("ai:more:{}", self.job), 1));
                }
                buttons.push(ui::button("New chat", "ai:new", 2));
                buttons.push(ui::link("Open Rove", site()));
                ui::message(vec![e], vec![ui::row(buttons)])
            }
        }
    }
}

/// Keeps a conversation within what rove.wtf takes: at most 60 messages and
/// about 250 KB, cut only where a new question starts (never between a tool
/// call and its result).
pub fn trim_conversation(mut messages: Vec<Value>) -> Vec<Value> {
    let fits = |m: &[Value]| m.len() <= 60 && serde_json::to_string(m).map(|s| s.len()).unwrap_or(0) <= 250_000;
    while !fits(&messages) {
        let next = messages.iter().enumerate().skip(1).find(|(_, m)| m["role"] == "user" && m["content"].is_string()).map(|(i, _)| i);
        match next {
            Some(i) => {
                messages.drain(..i);
            }
            None => return vec![],
        }
    }
    messages
}

/// Everything a job needs. The traits keep it testable without Discord,
/// rove.wtf or a real session.
pub struct Job<'a> {
    pub id: String,
    pub user_id: String,
    /// The conversation's channel (with the person, its key).
    pub channel: String,
    pub question: String,
    pub discord_token: String,
    pub memory: Vec<Value>,
    pub history: Vec<Value>,
    pub asker: &'a dyn Asker,
    pub tools: &'a dyn ToolRunner,
    pub out: &'a dyn Out,
    pub bot: &'a Bot,
    pub stop: Arc<AtomicBool>,
    /// Least time between two edits of the tracker (Discord's limits).
    pub edit_gap: Duration,
}

pub struct Outcome {
    pub tracker: Tracker,
}

struct Shown<'a> {
    out: &'a dyn Out,
    last: Option<Instant>,
    gap: Duration,
}

impl Shown<'_> {
    async fn show(&mut self, t: &Tracker, force: bool) {
        if let Some(last) = self.last {
            let wait = self.gap.saturating_sub(last.elapsed());
            if !wait.is_zero() {
                if !force && wait > Duration::from_millis(600) {
                    return;
                }
                tokio::time::sleep(wait).await;
            }
        }
        let _ = self.out.show(t.render()).await;
        self.last = Some(Instant::now());
    }
}

pub async fn run(job: Job<'_>) -> Outcome {
    let started = Instant::now();
    let mut t = Tracker {
        job: job.id.clone(),
        question: job.question.clone(),
        started_ms: util::now_ms(),
        steps: vec![],
        thinking: String::new(),
        answer: String::new(),
        end: None,
        seconds: 0,
    };
    let mut shown = Shown { out: job.out, last: None, gap: job.edit_gap };
    let mut messages = job.history.clone();
    messages.push(json!({"role": "user", "content": ui::clip(&job.question, 7900)}));
    messages = trim_conversation(messages);
    shown.show(&t, true).await;

    // Stop pressed anywhere: a file under bot/jobs.
    let watcher = {
        let (stop, dir, id) = (job.stop.clone(), job.bot.dir.clone(), job.id.clone());
        tokio::spawn(async move {
            loop {
                if dir.join("jobs").join(format!("{id}.stop.json")).exists() {
                    stop.store(true, Ordering::Relaxed);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
    };
    let stopped = || job.stop.load(Ordering::Relaxed);

    let mut end = End::Paused;
    'turns: for _turn in 0..MAX_TURNS {
        if stopped() {
            end = End::Stopped;
            break;
        }
        if started.elapsed() > MAX_RUNTIME {
            end = End::Failed("That ran for 30 minutes, the most one question may take.".into());
            break;
        }
        let mut body = json!({"discord": job.discord_token, "messages": messages, "surface": "discord"});
        if !job.memory.is_empty() {
            body["memory"] = json!(job.memory);
        }
        let reply = match job.asker.ask(body).await {
            Ok(r) => r,
            Err(why) => {
                // Keep the conversation valid for the next question.
                match messages.last() {
                    Some(m) if m["role"] == "user" && m["content"].is_string() => {
                        messages.pop();
                    }
                    Some(m) if m["role"] == "user" => messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": "(stopped)"}]})),
                    _ => {}
                }
                end = End::Failed(why);
                break;
            }
        };
        let content = reply["content"].as_array().cloned().unwrap_or_default();
        messages.push(json!({"role": "assistant", "content": content}));
        let texts: Vec<String> = content.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
        if !texts.is_empty() {
            t.answer = texts.join("\n\n");
            t.thinking = texts.last().cloned().unwrap_or_default();
        }
        let stop_reason = reply["stop_reason"].as_str().unwrap_or("");
        if stop_reason == "refusal" {
            end = End::Refused;
            break;
        }
        if stop_reason == "pause_turn" {
            continue;
        }
        let uses: Vec<Value> = content.iter().filter(|b| b["type"] == "tool_use").cloned().collect();
        if stop_reason != "tool_use" || uses.is_empty() {
            end = End::Answered;
            break;
        }
        let mut results = Vec::new();
        for (n, call) in uses.iter().enumerate() {
            let name = call["name"].as_str().unwrap_or("");
            let input = if call["input"].is_object() { call["input"].clone() } else { json!({}) };
            let id = call["id"].clone();
            let label = job.tools.describe(name, &input);
            if stopped() {
                t.steps.push((label, Mark::Declined));
                results.push(json!({"type": "tool_result", "tool_use_id": id, "content": "The user stopped Rove AI.", "is_error": true}));
                continue;
            }
            let step = t.steps.len();
            let mut allowed = true;
            if job.tools.risk(name) == Risk::Danger {
                t.steps.push((label.clone(), Mark::Waiting));
                shown.show(&t, true).await;
                allowed = wait_for_ok(&job, step).await;
                t.steps[step].1 = Mark::Running;
            } else {
                t.steps.push((label.clone(), Mark::Running));
            }
            if !allowed || stopped() {
                t.steps[step].1 = Mark::Declined;
                results.push(json!({"type": "tool_result", "tool_use_id": id, "content": if stopped() { "The user stopped Rove AI." } else { "The user declined this action." }, "is_error": true}));
                continue;
            }
            shown.show(&t, n == 0).await;
            // learn runs on rove.wtf, with the ticket rove.wtf gave for this exact call
            // (it proves Rove AI wrote the lesson, so it may count toward the community notes).
            let ran = if name == "learn" {
                let body = json!({"discord": job.discord_token, "op": "learn", "input": input, "ticket": reply["learn_tickets"][id.as_str().unwrap_or("")]});
                job.asker.lessons(body).await.map(|v| v["message"].as_str().unwrap_or("Saved.").to_owned())
            } else {
                job.tools.run(name, &input).await
            };
            match ran {
                Ok(out) => {
                    t.steps[step].1 = Mark::Done;
                    results.push(json!({"type": "tool_result", "tool_use_id": id, "content": out}));
                }
                Err(why) => {
                    t.steps[step].1 = Mark::Failed;
                    results.push(json!({"type": "tool_result", "tool_use_id": id, "content": why, "is_error": true}));
                }
            }
        }
        messages.push(json!({"role": "user", "content": results}));
        // Saved as it goes (closed off, so it is always a valid
        // conversation): a restart mid-job loses little.
        let mut saved = messages.clone();
        saved.push(json!({"role": "assistant", "content": [{"type": "text", "text": "(interrupted)"}]}));
        job.bot.save_conversation(&job.channel, &job.user_id, &saved);
        shown.show(&t, false).await;
        if stopped() {
            end = End::Stopped;
            break 'turns;
        }
    }
    watcher.abort();
    job.bot.clear_controls(&job.id);
    job.bot.save_conversation(&job.channel, &job.user_id, &messages);
    t.end = Some(end);
    t.seconds = started.elapsed().as_secs();
    shown.show(&t, true).await;
    Outcome { tracker: t }
}

async fn wait_for_ok(job: &Job<'_>, step: usize) -> bool {
    let until = Instant::now() + APPROVAL_WAIT;
    while Instant::now() < until {
        if job.bot.controlled(&job.id, &format!("ok{step}")) {
            return true;
        }
        if job.bot.controlled(&job.id, &format!("no{step}")) || job.stop.load(Ordering::Relaxed) || job.bot.controlled(&job.id, "stop") {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    false
}

