use crate::json::{flag, text};
use anyhow::{Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{interval, sleep, timeout};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

pub const CODE: usize = 6;
const NUDGE_START: i64 = 250;
const NUDGE_STOP: i64 = 80;
const FAR: i64 = 1_500;
const PAUSED_FAR: i64 = 500;
const NOTICE: i64 = 2_000;
const REJOIN: i64 = 2_000;
const GRACE: Duration = Duration::from_secs(3);
const WAIT: Duration = Duration::from_secs(15);

fn normal() -> f64 {
    1.0
}

fn seats() -> usize {
    3
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct From {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_idx: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binge_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Media {
    #[serde(rename = "type")]
    pub kind: String,
    pub meta_id: String,
    pub meta_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<i64>,
    #[serde(default)]
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<From>,
}

impl Media {
    pub fn key(&self) -> String {
        key(&self.meta_type, &self.meta_id, self.season.zip(self.episode))
    }

    pub fn label(&self) -> String {
        match self.season.zip(self.episode) {
            Some((s, e)) => format!("{} S{s} E{e}", self.title),
            None => self.title.clone(),
        }
    }
}

pub fn key(kind: &str, id: &str, episode: Option<(i64, i64)>) -> String {
    let (season, episode) = episode.map_or_else(Default::default, |(s, e)| (s.to_string(), e.to_string()));
    format!("{}|{id}|{season}|{episode}", kind.to_lowercase())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Shared {
    pub media_key: String,
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub addon_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

pub fn shareable(url: &str) -> bool {
    let url = url.to_lowercase();
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default().rsplit('@').next().unwrap_or_default();
    !host.is_empty() && !host.contains(char::is_whitespace) && !["localhost", "127.", "0.0.0.0", "[::1]"].iter().any(|own| host.starts_with(own))
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Playback {
    pub seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_id: Option<String>,
    pub paused: bool,
    pub position_ms: i64,
    #[serde(default = "normal")]
    pub rate: f64,
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_key: Option<String>,
    #[serde(default)]
    pub waiting: bool,
}

impl Playback {
    pub fn position(&self, now: i64, duration: i64) -> i64 {
        let gone = if self.paused { 0.0 } else { (now - self.at).max(0) as f64 * self.rate };
        let at = (self.position_ms + gone as i64).max(0);
        if duration > 0 { at.min(duration) } else { at }
    }

    fn newer(&self, than: &Self) -> bool {
        (self.seq, self.member_id.as_deref().unwrap_or_default()) > (than.seq, than.member_id.as_deref().unwrap_or_default())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub avatar_color: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Browsing,
    Loading,
    Buffering,
    Ready,
    Behind,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Presence {
    #[serde(default)]
    pub member_id: String,
    #[serde(default)]
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_ms: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Info {
    pub id: String,
    pub code: String,
    #[serde(default)]
    pub host_member_id: Option<String>,
    #[serde(default)]
    pub host_only: bool,
    pub media: Media,
    #[serde(default)]
    pub playback: Option<Playback>,
    #[serde(default = "seats")]
    pub max_members: usize,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Answer {
    pub party: Option<Info>,
    pub members: Vec<Member>,
    pub member_id: Option<String>,
    pub server_time_ms: Option<i64>,
    pub error: Option<String>,
}

pub fn explain(error: &str) -> &'static str {
    match error {
        "party_not_found" => "No watch party found with that code.",
        "party_full" => "This watch party is full.",
        "removed" | "not_member" => "You can't join this watch party.",
        "party_ended" => "This watch party has ended.",
        "rate_limited" => "Too many attempts. Try again in a few minutes.",
        "unavailable" => "Watch parties aren't available right now.",
        _ => "Couldn't reach the watch party. Check your connection.",
    }
}

pub fn clean(code: &str) -> String {
    code.to_uppercase().chars().filter(|c| "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(*c)).collect()
}

pub fn spaced(code: &str) -> String {
    if code.len() == CODE && code.is_ascii() { format!("{} {}", &code[..3], &code[3..]) } else { code.into() }
}

pub fn invite(code: &str) -> String {
    format!("Join my watch party with code {}\nhttps://nuvio.tv/party/{code}", spaced(code))
}

#[derive(Debug)]
pub struct Clock {
    server: i64,
    since: Instant,
    best: Duration,
}

impl Clock {
    pub fn new(local: i64) -> Self {
        Self { server: local, since: Instant::now(), best: Duration::MAX }
    }

    pub fn now(&self) -> i64 {
        self.server + self.since.elapsed().as_millis() as i64
    }

    pub fn hear(&mut self, server: i64, trip: Duration) {
        if trip <= self.best {
            *self = Self { server: server + trip.as_millis() as i64 / 2, since: Instant::now(), best: trip };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fix {
    Seek(i64),
    Speed(f64),
    Fine,
}

pub fn fix(position: i64, expected: i64, playback: &Playback, nudging: bool) -> Fix {
    let drift = position - expected;
    if playback.paused {
        return if drift.abs() > PAUSED_FAR { Fix::Seek(expected) } else { Fix::Fine };
    }
    match drift.abs() {
        d if d > FAR => Fix::Seek(expected),
        d if d > if nudging { NUDGE_STOP } else { NUDGE_START } => Fix::Speed(playback.rate * if drift > 0 { 0.95 } else { 1.05 }),
        _ => Fix::Fine,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Own {
    Behind(i64),
    CatchUp,
    Blocked,
}

pub fn own_seek(to: i64, party: i64, behind: bool) -> Own {
    match (to < party - REJOIN, behind) {
        (true, _) => Own::Behind(to),
        (_, true) => Own::CatchUp,
        _ => Own::Blocked,
    }
}

pub fn caught_up(gap: i64, playing: bool) -> bool {
    playing && gap <= REJOIN
}

pub fn rough_gap(gap: i64) -> i64 {
    ((gap.max(0) + 2_500) / 5_000 * 5_000).max(5_000)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Did {
    Paused,
    Resumed,
    Speed(f64),
    Moved(i64),
}

fn did(before: &Playback, now: &Playback) -> Option<Did> {
    if before.waiting || now.waiting || before.media_key != now.media_key {
        return None;
    }
    if before.paused != now.paused {
        return Some(if now.paused { Did::Paused } else { Did::Resumed });
    }
    if (before.rate - now.rate).abs() > 0.01 {
        return Some(Did::Speed(now.rate));
    }
    ((now.position_ms - before.position(now.at, 0)).abs() > NOTICE).then_some(Did::Moved(now.position_ms))
}

#[derive(Debug)]
pub struct Party {
    pub id: String,
    pub code: String,
    pub me: String,
    pub host: Option<String>,
    pub host_only: bool,
    pub members: Vec<Member>,
    pub presence: HashMap<String, Presence>,
    pub media: Media,
    pub max: usize,
    pub connected: bool,
    pub sharing: bool,
    pub shared: Option<Shared>,
    pub playback: Option<Playback>,
    pub clock: Clock,
    ignored: HashSet<String>,
    waiting: Option<Instant>,
    resumed: Option<Instant>,
}

impl Party {
    pub fn new(answer: Answer, clock: Clock) -> Option<Self> {
        let (info, me) = (answer.party?, answer.member_id?);
        let key = info.media.key();
        Some(Self {
            id: info.id,
            code: info.code,
            me,
            host: info.host_member_id,
            host_only: info.host_only,
            members: answer.members,
            presence: HashMap::new(),
            playback: info.playback.filter(|p| p.media_key.as_ref().is_none_or(|k| *k == key)),
            media: info.media,
            max: info.max_members,
            connected: false,
            sharing: false,
            shared: None,
            clock,
            ignored: HashSet::new(),
            waiting: None,
            resumed: None,
        })
    }

    pub fn hosting(&self) -> bool {
        self.host.as_ref() == Some(&self.me)
    }

    pub fn can_control(&self) -> bool {
        !self.host_only || self.hosting()
    }

    pub fn name(&self, id: &str) -> Option<&str> {
        self.members.iter().find(|m| m.id == id).map(|m| m.display_name.as_str())
    }

    pub fn expected(&self, duration: i64) -> Option<i64> {
        Some(self.playback.as_ref()?.position(self.clock.now(), duration))
    }

    pub fn holding_up(&self) -> Vec<&str> {
        let key = self.media.key();
        let mut out: Vec<&str> = self.presence.values().filter(|p| p.media_key.as_ref() == Some(&key) && matches!(p.status, Status::Loading | Status::Buffering) && !self.ignored.contains(&p.member_id)).map(|p| p.member_id.as_str()).collect();
        out.sort_unstable();
        out
    }

    fn ignore_slow(&mut self) {
        self.ignored.extend(self.holding_up().into_iter().map(str::to_string).collect::<Vec<_>>());
    }

    pub fn accept(&mut self, new: Playback) -> Option<Did> {
        if new.media_key.as_ref().is_some_and(|k| *k != self.media.key()) || (self.host_only && new.member_id != self.host) {
            return None;
        }
        if self.playback.as_ref().is_some_and(|old| !new.newer(old)) {
            return None;
        }
        let old = self.playback.replace(new.clone())?;
        self.resuming(&old, &new);
        if new.member_id.as_ref() == Some(&self.me) { None } else { did(&old, &new) }
    }

    fn resuming(&mut self, old: &Playback, new: &Playback) {
        if old.paused && !new.paused {
            self.resumed = Some(Instant::now());
            if old.waiting {
                self.ignored.clear();
                self.ignore_slow();
            }
        }
    }

    pub fn publish(&mut self, paused: bool, position_ms: i64, rate: f64, waiting: bool) -> Option<Playback> {
        if !self.can_control() {
            return None;
        }
        let new = Playback {
            seq: self.playback.as_ref().map_or(0, |p| p.seq) + 1,
            member_id: Some(self.me.clone()),
            paused,
            position_ms: position_ms.max(0),
            rate: rate.clamp(0.25, 4.0),
            at: self.clock.now(),
            media_key: Some(self.media.key()),
            waiting,
        };
        if let Some(old) = self.playback.replace(new.clone()) {
            self.resuming(&old, &new);
        }
        self.waiting = waiting.then(Instant::now);
        Some(new)
    }

    pub fn change_media(&mut self, media: Media, playback: Option<Playback>) -> bool {
        let changed = media.key() != self.media.key();
        self.media = media;
        if changed {
            let key = self.media.key();
            self.playback = playback.filter(|p| p.media_key.as_ref().is_none_or(|k| *k == key));
            self.shared.take_if(|s| s.media_key != key);
            self.ignored.clear();
            self.waiting = None;
        } else if let Some(p) = playback {
            self.accept(p);
        }
        changed
    }

    pub fn heard_status(&mut self, p: Presence) {
        if p.status == Status::Ready {
            self.ignored.remove(&p.member_id);
        }
        self.presence.insert(p.member_id.clone(), p);
    }

    pub fn absorb(&mut self, answer: Answer) -> bool {
        let Some(info) = answer.party else { return false };
        self.presence.retain(|id, _| answer.members.iter().any(|m| m.id == *id));
        self.members = answer.members;
        self.host = info.host_member_id;
        self.host_only = info.host_only;
        self.max = info.max_members;
        if info.media.key() != self.media.key() {
            return self.change_media(info.media, info.playback);
        }
        if let Some(p) = info.playback {
            self.accept(p);
        }
        false
    }

    pub fn left(&mut self, id: &str, host: Option<String>) -> Option<String> {
        let name = self.name(id).map(str::to_string);
        if self.host.as_deref() == Some(id) {
            self.shared = None;
        }
        self.members.retain(|m| m.id != id);
        self.presence.remove(id);
        self.ignored.remove(id);
        self.host = host.or(self.host.take());
        name
    }

    fn leads(&self) -> bool {
        let online = |id: &String| *id == self.me || self.presence.contains_key(id);
        match &self.host {
            Some(host) if self.host_only || online(host) => *host == self.me,
            _ => self.members.iter().find(|m| online(&m.id)).is_none_or(|m| m.id == self.me),
        }
    }

    pub fn wait_for_all(&mut self) -> Option<Playback> {
        if !self.connected || !self.leads() {
            self.waiting = None;
            return None;
        }
        let now = self.playback.clone()?;
        let slow = !self.holding_up().is_empty();
        if !now.paused {
            let settled = self.resumed.is_none_or(|t| t.elapsed() > GRACE);
            return if slow && settled { self.publish(true, now.position(self.clock.now(), 0), now.rate, true) } else { None };
        }
        if !now.waiting {
            return None;
        }
        let since = *self.waiting.get_or_insert_with(Instant::now);
        let stuck = self.holding_up().contains(&self.me.as_str());
        if slow && (since.elapsed() < WAIT || stuck) {
            return None;
        }
        self.publish(false, now.position_ms, now.rate, false)
    }
}

pub enum Heard {
    Connected(bool),
    Said(String, Value),
    Presence(Map<String, Value>, Vec<String>),
}

pub fn socket(base: &str, key: &str) -> String {
    let base = base.replacen("http", "ws", 1);
    format!("{base}/realtime/v1/websocket?apikey={key}&vsn=1.0.0")
}

fn frame(topic: &str, event: &str, payload: Value, count: &mut u64) -> Message {
    *count += 1;
    Message::text(json!({ "topic": topic, "event": event, "payload": payload, "ref": count.to_string(), "join_ref": "1" }).to_string())
}

fn seen(entries: Option<&Value>) -> Map<String, Value> {
    let entries = entries.and_then(Value::as_object).cloned().unwrap_or_default();
    entries.into_iter().map(|(id, v)| (id, v["metas"].as_array().and_then(|m| m.last()).cloned().unwrap_or(Value::Null))).collect()
}

pub async fn talk(url: &str, token: &str, party: &str, me: &str, out: &mut UnboundedReceiver<(String, Value)>, tell: &(impl Fn(Heard) + Sync)) -> Result<()> {
    let (socket, _) = timeout(Duration::from_secs(15), connect_async(url)).await??;
    let (mut to, mut from) = socket.split();
    let (topic, mut count) = (format!("realtime:watch-party:{party}"), 0);
    let config = json!({ "broadcast": { "ack": false, "self": false }, "presence": { "key": me, "enabled": true }, "postgres_changes": [], "private": true });
    to.send(frame(&topic, "phx_join", json!({ "config": config, "access_token": token }), &mut count)).await?;
    let mut beat = interval(Duration::from_secs(25));
    beat.tick().await;
    let (mut joined, mut answered) = (false, true);
    loop {
        tokio::select! {
            _ = beat.tick() => {
                if !std::mem::take(&mut answered) || !joined {
                    bail!("the watch party connection went quiet");
                }
                to.send(frame("phoenix", "heartbeat", json!({}), &mut count)).await?;
            }
            said = out.recv() => {
                let Some((event, payload)) = said else {
                    to.send(frame(&topic, "phx_leave", json!({}), &mut count)).await?;
                    to.close().await?;
                    return Ok(());
                };
                if joined {
                    let message = match event.as_str() {
                        "track" => frame(&topic, "presence", json!({ "type": "presence", "event": "track", "payload": payload }), &mut count),
                        _ => frame(&topic, "broadcast", json!({ "type": "broadcast", "event": event, "payload": payload }), &mut count),
                    };
                    to.send(message).await?;
                }
            }
            message = from.next() => {
                let Message::Text(body) = message.ok_or_else(|| anyhow!("the watch party connection closed"))?? else { continue };
                let v: Value = serde_json::from_str(&body)?;
                answered = true;
                if v["topic"] != topic.as_str() {
                    continue;
                }
                match v["event"].as_str().unwrap_or_default() {
                    "phx_reply" if v["ref"] == "1" => {
                        if v["payload"]["status"] != "ok" {
                            bail!("the watch party connection was refused");
                        }
                        joined = true;
                        tell(Heard::Connected(true));
                    }
                    "phx_error" | "phx_close" => bail!("the watch party connection closed"),
                    "broadcast" => if let Some(event) = text(&v["payload"], "event") {
                        tell(Heard::Said(event, v["payload"]["payload"].clone()));
                    },
                    "presence_state" => tell(Heard::Presence(seen(Some(&v["payload"])), vec![])),
                    "presence_diff" => {
                        let joins = seen(v["payload"].get("joins"));
                        let gone = seen(v["payload"].get("leaves")).into_iter().map(|l| l.0).filter(|id| !joins.contains_key(id)).collect();
                        tell(Heard::Presence(joins, gone));
                    }
                    _ => {}
                }
            }
        }
    }
}

pub async fn pause_before_retry(out: &mut UnboundedReceiver<(String, Value)>) -> bool {
    tokio::select! {
        _ = sleep(Duration::from_secs(3)) => true,
        gone = async { while out.recv().await.is_some() {} } => { let () = gone; false }
    }
}

pub fn host_only(payload: &Value) -> Option<bool> {
    payload.get("host_only")?.is_boolean().then(|| flag(payload, "host_only"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    fn media(episode: i64) -> Media {
        Media { kind: "series".into(), meta_type: "series".into(), meta_id: "tt1".into(), season: Some(1), episode: Some(episode), title: "Show".into(), ..Default::default() }
    }

    fn party(me: &str) -> Party {
        let answer = json!({ "party": { "id": "p", "code": "ABC234", "host_member_id": "a", "media": media(1) }, "members": [{ "id": "a", "display_name": "Ann" }, { "id": "b", "display_name": "Ben" }], "member_id": me });
        let mut p = Party::new(serde_json::from_value(answer).unwrap(), Clock::new(1_000_000)).unwrap();
        p.connected = true;
        p
    }

    fn slow(id: &str, status: Status) -> Presence {
        Presence { member_id: id.into(), status, media_key: Some(media(1).key()), behind_ms: None }
    }

    #[test]
    fn codes_and_links() {
        assert_eq!((clean("abc-2 34o"), spaced("ABC234")), ("ABC234".into(), "ABC 234".into()));
        assert_eq!(media(2).key(), "series|tt1|1|2");
        assert_eq!(key("Movie", "tt9", None), "movie|tt9||");
        assert!(shareable("https://cdn.example/x.mkv"));
        for own in ["http://127.0.0.1:9/x", "http://localhost/x", "http://a@127.0.0.1/x", "http://[::1]/x", "file:///c", "http:// x", "https://"] {
            assert!(!shareable(own), "{own}");
        }
    }

    #[test]
    fn position_follows_the_clock() {
        let p = Playback { position_ms: 10_000, rate: 2.0, at: 1_000, ..Default::default() };
        assert_eq!((p.position(4_000, 0), p.position(4_000, 12_000), p.position(0, 0)), (16_000, 12_000, 10_000));
        assert_eq!(Playback { paused: true, ..p }.position(4_000, 0), 10_000);
    }

    #[test]
    fn small_drift_is_nudged_and_big_drift_jumps() {
        let p = Playback { rate: 1.0, ..Default::default() };
        assert_eq!(fix(10_200, 10_000, &p, false), Fix::Fine);
        assert_eq!(fix(10_200, 10_000, &p, true), Fix::Speed(0.95));
        assert_eq!(fix(9_600, 10_000, &p, false), Fix::Speed(1.05));
        assert_eq!(fix(12_000, 10_000, &p, false), Fix::Seek(10_000));
        assert_eq!(fix(10_600, 10_000, &Playback { paused: true, ..p }, false), Fix::Seek(10_000));
    }

    #[test]
    fn only_newer_changes_count() {
        let mut p = party("b");
        let said = |seq, by: &str, paused, at| Playback { seq, member_id: Some(by.into()), paused, position_ms: at, rate: 1.0, at: 1_000_000, media_key: Some(media(1).key()), waiting: false };
        assert_eq!(p.accept(said(1, "a", false, 0)), None);
        assert_eq!(p.accept(said(2, "a", true, 0)), Some(Did::Paused));
        assert_eq!(p.accept(said(2, "a", false, 0)), None);
        assert_eq!(p.accept(said(3, "a", true, 60_000)), Some(Did::Moved(60_000)));
        assert_eq!(p.publish(false, 60_000, 1.0, false).unwrap().seq, 4);
        p.host_only = true;
        assert!(p.publish(true, 0, 1.0, false).is_none());
        assert_eq!(p.accept(said(9, "b", true, 0)), None);
        assert_eq!(p.playback.as_ref().unwrap().seq, 4);
        let other = Playback { media_key: Some(media(2).key()), ..said(10, "a", true, 0) };
        assert_eq!(p.accept(other), None);
    }

    #[test]
    fn the_host_waits_for_slow_members_but_not_forever() {
        let mut p = party("a");
        p.publish(false, 5_000, 1.0, false);
        p.heard_status(slow("b", Status::Buffering));
        assert!(p.wait_for_all().unwrap().waiting);
        assert!(p.wait_for_all().is_none());
        p.heard_status(slow("b", Status::Ready));
        assert!(!p.wait_for_all().unwrap().paused);
        p.resumed = None;
        p.heard_status(slow("b", Status::Loading));
        assert!(p.wait_for_all().unwrap().paused);
        p.waiting = Instant::now().checked_sub(WAIT);
        assert!(!p.wait_for_all().unwrap().paused);
        p.resumed = None;
        assert!(p.wait_for_all().is_none());
        let mut guest = party("b");
        guest.publish(false, 0, 1.0, false);
        guest.heard_status(slow("a", Status::Buffering));
        assert!(guest.wait_for_all().is_none());
    }

    #[test]
    fn a_new_episode_starts_clean() {
        let mut p = party("b");
        p.publish(false, 5_000, 1.0, false);
        p.shared = Some(Shared { media_key: media(1).key(), ..Default::default() });
        assert!(p.change_media(media(2), None));
        assert!(p.playback.is_none() && p.shared.is_none());
        assert_eq!(p.left("a", Some("b".into())).as_deref(), Some("Ann"));
        assert!(p.hosting());
    }

    #[test]
    fn guests_can_fall_behind_and_catch_up() {
        assert_eq!(own_seek(1_000, 60_000, false), Own::Behind(1_000));
        assert_eq!(own_seek(59_000, 60_000, true), Own::CatchUp);
        assert_eq!(own_seek(90_000, 60_000, false), Own::Blocked);
        assert!(caught_up(1_500, true) && !caught_up(1_500, false) && !caught_up(9_000, true));
        assert_eq!((rough_gap(0), rough_gap(12_600)), (5_000, 15_000));
    }

    #[tokio::test]
    async fn talks_to_the_party_channel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = socket(&format!("http://{}", listener.local_addr().unwrap()), "pub");
        let (say, mut out) = tokio::sync::mpsc::unbounded_channel();
        let (tell, told) = channel();
        let client = tokio::spawn(async move { talk(&url, "secret", "p", "me", &mut out, &|h| tell.send(h).unwrap()).await });
        let mut server = accept_async(listener.accept().await.unwrap().0).await.unwrap();
        let read = |m: Message| serde_json::from_str::<Value>(m.to_text().unwrap()).unwrap();
        let join = read(server.next().await.unwrap().unwrap());
        assert_eq!((&join["topic"], &join["event"], &join["payload"]["access_token"]), (&json!("realtime:watch-party:p"), &json!("phx_join"), &json!("secret")));
        assert_eq!(join["payload"]["config"]["presence"]["key"], "me");
        let topic = join["topic"].clone();
        for (event, payload) in [
            ("phx_reply", json!({ "status": "ok" })),
            ("presence_diff", json!({ "joins": { "b": { "metas": [{ "status": "ready" }] } }, "leaves": { "b": { "metas": [] }, "c": { "metas": [] } } })),
            ("broadcast", json!({ "event": "state", "type": "broadcast", "payload": { "seq": 1 } })),
        ] {
            server.send(Message::text(json!({ "topic": topic, "event": event, "payload": payload, "ref": "1" }).to_string())).await.unwrap();
        }
        let next = || told.recv_timeout(Duration::from_secs(5)).unwrap();
        tokio::task::yield_now().await;
        sleep(Duration::from_millis(200)).await;
        assert!(matches!(next(), Heard::Connected(true)));
        assert!(matches!(next(), Heard::Presence(joins, gone) if joins["b"]["status"] == "ready" && gone == ["c"]));
        assert!(matches!(next(), Heard::Said(event, v) if event == "state" && v["seq"] == 1));
        say.send(("status".into(), json!({ "member_id": "me" }))).unwrap();
        let sent = read(server.next().await.unwrap().unwrap());
        assert_eq!((&sent["event"], &sent["payload"]["event"]), (&json!("broadcast"), &json!("status")));
        drop(say);
        assert_eq!(read(server.next().await.unwrap().unwrap())["event"], "phx_leave");
        let _ = server.next().await;
        client.await.unwrap().unwrap();
    }
}
