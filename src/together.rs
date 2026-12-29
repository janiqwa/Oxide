use crate::core::{Core, Target, find_meta, hex, now_ms, post, with};
use crate::playback::time;
use crate::{ChatRow, Page, PartyMember, Together as View};
use nuvio::addon::{Meta, Video};
use nuvio::json::text;
use nuvio::party::{self, Answer, Clock, Did, Fix, From, Heard, Media, Member, Own, Party, Playback, Presence, Shared, Status};
use nuvio::player::Command;
use nuvio::stream::{Source, Stream};
use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

const MESSAGE: usize = 500;
const HISTORY: usize = 200;

struct Line {
    key: String,
    id: Option<i64>,
    row: ChatRow,
}

pub struct Together {
    pub party: Party,
    say: UnboundedSender<(String, Value)>,
    _alive: Arc<()>,
    beat: Instant,
    checked: Instant,
    drawn: Instant,
    pub heard: Instant,
    pub speed: f64,
    nudging: bool,
    behind: bool,
    lead: i64,
    sought: Option<Instant>,
    fixed: Instant,
    slow: Option<Instant>,
    save: u64,
    sent: Option<Shared>,
    members: Vec<PartyMember>,
    chat: Vec<Line>,
}

pub fn connect(ui: &crate::App) {
    let v = ui.global::<View>();
    v.on_start(|| with(Core::start_party));
    v.on_join(|code| with(|c| c.join_party(&code)));
    v.on_leave(|| with(|c| c.leave_party(false)));
    v.on_end(|| with(|c| c.leave_party(true)));
    v.on_watch(|| with(Core::open_party_media));
    v.on_catch_up(|| with(Core::catch_up));
    v.on_switch(|| with(Core::switch_party));
    v.on_only_host(|on| with(|c| c.set_host_only(on)));
    v.on_share(|on| with(|c| c.share_stream(on)));
    v.on_remove(|id| with(|c| c.remove_member(&id)));
    v.on_send(|t| with(|c| c.send_chat(&t)));
    v.on_retry(|key| with(|c| c.retry_chat(&key)));
    v.on_opened(|| with(Core::party_opened));
}

fn known_host(url: &Option<String>) -> Option<String> {
    let hosts = ["https://image.tmdb.org/", "https://images.metahub.space/", "https://live.metahub.space/", "https://episodes.metahub.space/"];
    url.clone().filter(|u| hosts.iter().any(|h| u.starts_with(h)))
}

fn target_key(t: &Target) -> String {
    party::key(&t.meta.kind, &t.meta.id, t.video.as_ref().map(|v| (v.season, v.episode)))
}

fn media_of(t: &Target, stream: Option<&Stream>) -> Media {
    let video = t.video.as_ref();
    let source = stream.map(|s| {
        let (info_hash, file_idx) = match &s.source {
            Source::Torrent { hash, file_idx, .. } => (Some(hash.clone()), *file_idx),
            _ => (None, None),
        };
        From { info_hash, file_idx, filename: s.filename.clone(), video_size: s.size, binge_group: s.binge_group.clone(), name: Some(s.name.clone()) }
    });
    Media {
        kind: t.meta.kind.clone(),
        meta_id: t.meta.id.clone(),
        meta_type: t.meta.kind.clone(),
        video_id: Some(t.id().to_string()),
        season: video.map(|v| v.season),
        episode: video.map(|v| v.episode),
        title: t.meta.name.clone(),
        episode_title: video.map(|v| v.title.clone()),
        description: video.and_then(|v| v.overview.clone()).or_else(|| t.meta.description.clone()),
        poster: known_host(&t.meta.poster),
        background: known_host(&t.meta.background),
        logo: known_host(&t.meta.logo),
        source,
    }
}

fn target_of(media: &Media, meta: Option<Meta>) -> Target {
    let meta = meta.unwrap_or_else(|| Meta {
        id: media.meta_id.clone(),
        kind: media.meta_type.clone(),
        name: media.title.clone(),
        poster: media.poster.clone(),
        background: media.background.clone(),
        logo: media.logo.clone(),
        description: media.description.clone(),
        ..Default::default()
    });
    let video = media.season.zip(media.episode).map(|(season, episode)| {
        meta.videos.iter().find(|v| (v.season, v.episode) == (season, episode)).cloned().unwrap_or_else(|| Video {
            id: media.video_id.clone().unwrap_or_else(|| format!("{}:{season}:{episode}", media.meta_id)),
            title: media.episode_title.clone().unwrap_or_default(),
            season,
            episode,
            ..Default::default()
        })
    });
    Target { meta, video }
}

impl Core {
    fn view(&self) -> View<'_> {
        self.ui.global::<View>()
    }

    pub fn party_failed(&mut self, error: &str) {
        self.view().set_busy(false);
        self.view().set_error(party::explain(error).into());
    }

    fn device(&mut self) -> String {
        if self.state.device.is_empty() {
            self.state.device = self.client_id.clone();
            self.save();
        }
        self.state.device.clone()
    }

    pub fn party_opened(&mut self) {
        self.view().set_error("".into());
        self.view().set_signed_in(self.state.email.is_some());
        self.show_party();
    }

    fn start_party(&mut self) {
        let Some(t) = self.target.clone().filter(|_| self.ui.get_page() == Page::Player) else { return };
        let media = media_of(&t, self.player.as_ref().and_then(|s| s.stream.as_ref()));
        self.enter_party("create", json!({ "p_media": media, "p_playback": null }));
    }

    pub fn join_party(&mut self, code: &str) {
        let code = party::clean(code);
        if code.len() != party::CODE {
            return self.view().set_error("Enter the 6-character code your friend shared.".into());
        }
        if self.party.as_ref().is_some_and(|t| t.party.code == code) {
            return self.open_party_media();
        }
        if self.ui.get_pin_cover() || (self.account.is_none() && self.state.email.is_some()) {
            self.joining = Some(code);
            self.view().set_busy(true);
            if !self.ui.get_busy() && !self.ui.get_pin_cover() {
                self.sync();
            }
            return;
        }
        self.enter_party("join", json!({ "p_code": code }));
    }

    pub fn join_from_discord(&mut self, code: &str) {
        self.party_opened();
        self.view().set_open(true);
        self.join_party(code);
    }

    pub fn join_waiting(&mut self) {
        if let Some(code) = self.joining.take() {
            self.join_party(&code);
        }
    }

    fn enter_party(&mut self, how: &'static str, mut body: Value) {
        let Some(account) = self.account.clone() else {
            if self.state.email.is_some() {
                self.sync();
                return self.party_failed("network");
            }
            self.view().set_busy(false);
            return self.view().set_error("Sign in to your Nuvio account to use watch parties.".into());
        };
        if !account.parties {
            return self.party_failed("unavailable");
        }
        let me = self.profiles.iter().find(|p| p.index == self.state.profile);
        body["p_display_name"] = json!(me.map_or("Oxide user".into(), |p| p.name.chars().take(40).collect::<String>()));
        body["p_avatar_color"] = json!(me.map(|p| p.color.clone()));
        body["p_avatar_url"] = Value::Null;
        body["p_profile_index"] = json!(self.state.profile);
        body["p_device_id"] = json!(self.device());
        self.view().set_busy(true);
        self.view().set_error("".into());
        self.rt.spawn(async move {
            let got = account.party::<Answer>(how, body).await;
            post(move |c| match got {
                Ok(Answer { error: Some(e), .. }) => c.party_failed(&e),
                Ok(answer) => c.entered_party(answer),
                Err(_) => c.party_failed("network"),
            });
        });
    }

    fn entered_party(&mut self, answer: Answer) {
        let clock = Clock::new(answer.server_time_ms.unwrap_or_else(now_ms));
        let (Some(party), Some(account)) = (Party::new(answer, clock), self.account.clone()) else { return self.party_failed("network") };
        self.drop_party();
        self.view().set_busy(false);
        let (say, mut out) = unbounded_channel();
        let alive = Arc::new(());
        let (weak, id, me) = (Arc::downgrade(&alive), party.id.clone(), party.me.clone());
        let hosting = party.hosting();
        let now = Instant::now();
        self.party = Some(Together { party, say, _alive: alive, beat: now, checked: now, drawn: now, heard: now, speed: 0.0, nudging: false, behind: false, lead: 0, sought: None, fixed: now, slow: None, save: 0, sent: None, members: vec![], chat: vec![] });
        let link = account.clone();
        self.rt.spawn(async move {
            loop {
                if link.party::<i64>("clock", json!({})).await.is_ok() {
                    let (url, token) = link.live().await;
                    let heard = id.clone();
                    let _ = party::talk(&url, &token, &id, &me, &mut out, &|h| {
                        let id = heard.clone();
                        post(move |c| c.party_heard(&id, h));
                    })
                    .await;
                }
                let lost = id.clone();
                post(move |c| c.party_heard(&lost, Heard::Connected(false)));
                if !party::pause_before_retry(&mut out).await {
                    break;
                }
            }
        });
        self.rt.spawn(async move {
            for _ in 0..4 {
                let asked = Instant::now();
                if let Ok(server) = account.party::<i64>("clock", json!({})).await {
                    let trip = asked.elapsed();
                    post(move |c| {
                        if let Some(t) = c.party.as_mut() {
                            t.party.clock.hear(server, trip);
                        }
                    });
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        });
        self.rt.spawn(async move {
            while weak.strong_count() > 0 {
                post(Core::party_tick);
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        self.load_chat();
        self.show_party();
        if !hosting {
            self.view().set_open(false);
            self.open_party_media();
        }
    }

    fn party_call(&mut self, name: &'static str, mut body: Value) {
        let (Some(t), Some(account)) = (&self.party, self.account.clone()) else { return };
        let id = t.party.id.clone();
        body["p_party_id"] = json!(id);
        body["p_device_id"] = json!(self.device());
        self.rt.spawn(async move {
            if let Ok(answer) = account.party::<Answer>(name, body).await {
                post(move |c| c.party_answered(&id, answer));
            }
        });
    }

    fn party_answered(&mut self, id: &str, answer: Answer) {
        let Some(t) = self.party.as_mut().filter(|t| t.party.id == id) else { return };
        match answer.error.as_deref() {
            Some("not_member") => {
                let code = t.party.code.clone();
                self.drop_party();
                self.join_party(&code);
            }
            Some("party_ended") => self.party_over("The watch party has ended"),
            Some(_) => {}
            None => {
                let before: Vec<String> = t.party.members.iter().map(|m| m.id.clone()).collect();
                let moved = t.party.absorb(answer);
                let new: Vec<String> = t.party.members.iter().filter(|m| !before.contains(&m.id)).map(|m| m.display_name.clone()).collect();
                for name in new {
                    self.toast(format!("{name} joined the watch party"));
                }
                if moved {
                    self.party_moved();
                }
                self.show_party();
            }
        }
    }

    fn drop_party(&mut self) {
        if self.party.take().is_some() {
            self.send(Command::Tune(nuvio::tune::settings(&self.state.tunes)));
        }
        self.show_party();
    }

    fn party_over(&mut self, why: &str) {
        self.drop_party();
        self.toast(why);
    }

    fn leave_party(&mut self, end: bool) {
        self.party_call(if end { "end" } else { "leave" }, json!({}));
        self.drop_party();
    }

    pub fn leave_before_quitting(&mut self) {
        let device = self.device();
        let (Some(t), Some(account)) = (self.party.take(), self.account.clone()) else { return };
        let body = json!({ "p_party_id": t.party.id, "p_device_id": device });
        let _ = self.rt.block_on(async { tokio::time::timeout(Duration::from_millis(1500), account.party::<Answer>("leave", body)).await });
    }

    fn set_host_only(&mut self, on: bool) {
        if let Some(t) = self.party.as_mut().filter(|t| t.party.hosting()) {
            t.party.host_only = on;
            self.party_call("set_host_only", json!({ "p_host_only": on }));
            self.show_party();
        }
    }

    fn remove_member(&mut self, id: &str) {
        self.party_call("remove_member", json!({ "p_member_id": id }));
    }

    fn share_stream(&mut self, on: bool) {
        if let Some(t) = self.party.as_mut() {
            t.party.sharing = on;
            self.update_shared();
            self.show_party();
        }
    }

    fn sharable(&self) -> Option<Shared> {
        let (t, s) = (self.target.as_ref()?, self.player.as_ref()?);
        let stream = s.stream.as_ref().filter(|_| s.snapshot.loaded && party::shareable(&s.media.url))?;
        Some(Shared {
            media_key: target_key(t),
            url: s.media.url.clone(),
            headers: s.media.headers.iter().cloned().collect(),
            name: Some(stream.name.clone()),
            description: Some(stream.description.clone()),
            addon_name: stream.addon.clone(),
            filename: stream.filename.clone(),
        })
    }

    fn update_shared(&mut self) {
        let now = self.sharable();
        let Some(t) = self.party.as_mut().filter(|t| t.party.hosting()) else { return };
        let now = now.filter(|s| t.party.sharing && s.media_key == t.party.media.key());
        if now != t.sent {
            t.tell("stream", json!({ "member_id": t.party.me, "stream": now }));
            t.sent = now;
        }
    }

    fn party_heard(&mut self, id: &str, heard: Heard) {
        let Some(t) = self.party.as_mut().filter(|t| t.party.id == id) else { return };
        match heard {
            Heard::Connected(on) => {
                t.party.connected = on;
                if on {
                    t.introduce();
                    t.tell("state_request", json!({ "member_id": t.party.me }));
                    self.load_chat();
                    self.party_call("heartbeat", json!({}));
                }
            }
            Heard::Presence(joins, gone) => {
                for (id, v) in joins {
                    let known: Presence = serde_json::from_value(v).unwrap_or_default();
                    if id != t.party.me {
                        t.party.presence.entry(id.clone()).or_insert(Presence { member_id: id, ..known });
                    }
                }
                let before = t.party.presence.len();
                t.party.presence.retain(|id, _| *id == t.party.me || !gone.contains(id));
                if t.party.presence.len() < before {
                    t.tell("state_request", json!({ "member_id": t.party.me }));
                }
            }
            Heard::Said(event, v) => self.party_said(&event, v),
        }
        self.show_party();
    }

    fn party_said(&mut self, event: &str, v: Value) {
        let Some(t) = self.party.as_mut() else { return };
        let from = text(&v, "member_id");
        let mine = from.as_ref() == Some(&t.party.me);
        match event {
            "state" => {
                let Ok(new) = serde_json::from_value::<Playback>(v) else { return };
                let who = new.member_id.as_deref().and_then(|id| t.party.name(id)).unwrap_or("Someone").to_string();
                if let Some(did) = t.party.accept(new) {
                    t.sought = None;
                    let said = match did {
                        Did::Paused => format!("{who} paused"),
                        Did::Resumed => format!("{who} resumed"),
                        Did::Speed(r) => format!("{who} changed the speed to {r}x"),
                        Did::Moved(ms) => format!("{who} skipped to {}", time(ms as f64 / 1000.0)),
                    };
                    self.toast(said);
                }
            }
            "state_request" if !mine => t.introduce(),
            "status" if !mine => {
                if let Ok(p) = serde_json::from_value(v) {
                    t.party.heard_status(p);
                }
            }
            "control" => {
                if let Some(on) = party::host_only(&v).filter(|on| *on != t.party.host_only) {
                    t.party.host_only = on;
                    if !t.party.hosting() {
                        self.toast(if on { "Only the host can control playback now" } else { "Everyone can control playback now" });
                    }
                }
            }
            "member_joined" => self.party_call("heartbeat", json!({})),
            "member_left" => {
                let Some(id) = from else { return };
                if mine {
                    if text(&v, "reason").as_deref() == Some("removed") {
                        self.party_over("You were removed from the watch party");
                    } else {
                        self.party_call("heartbeat", json!({}));
                    }
                } else if let Some(name) = t.party.left(&id, text(&v, "host_member_id")) {
                    self.toast(format!("{name} left the watch party"));
                }
            }
            "ended" => self.party_over("The watch party has ended"),
            "media" => {
                let playback = serde_json::from_value(v["playback"].clone()).ok();
                if let Ok(media) = serde_json::from_value(v["media"].clone())
                    && t.party.change_media(media, playback)
                {
                    self.party_moved();
                }
            }
            "stream" if !t.party.hosting() && from == t.party.host => {
                t.party.shared = serde_json::from_value::<Shared>(v["stream"].clone()).ok().filter(|s| party::shareable(&s.url));
                if t.party.shared.is_some() && self.choosing_for_party() {
                    self.open_party_media();
                }
            }
            "chat" => self.add_chat(vec![v]),
            _ => {}
        }
    }

    fn choosing_for_party(&self) -> bool {
        let key = self.party.as_ref().map(|t| t.party.media.key());
        self.ui.get_page() == Page::Streams && self.listed.as_ref().map(target_key) == key
    }

    pub fn watching_party(&self) -> bool {
        self.ui.get_page() == Page::Player && self.party.as_ref().is_some_and(|t| self.target.as_ref().map(target_key) == Some(t.party.media.key()))
    }

    pub fn party_guest(&self) -> bool {
        self.watching_party() && self.party.as_ref().is_some_and(|t| !t.party.hosting())
    }

    pub fn party_start_ms(&self) -> Option<i64> {
        let t = self.party.as_ref().filter(|_| self.watching_party())?;
        t.party.expected(0).or((!t.party.hosting()).then_some(0))
    }

    pub fn party_speed(&self) -> Option<f64> {
        Some(self.party.as_ref().filter(|_| self.watching_party())?.party.playback.as_ref()?.rate)
    }

    fn party_moved(&mut self) {
        let Some(t) = self.party.as_mut() else { return };
        (t.behind, t.sought) = (false, None);
        let label = t.party.media.label();
        self.toast(format!("The party is now watching {label}"));
        if !self.party.as_ref().unwrap().party.hosting() && matches!(self.ui.get_page(), Page::Player | Page::Streams) {
            self.open_party_media();
        }
    }

    pub fn party_playing(&mut self) {
        let Some(t) = self.party.as_mut() else { return };
        t.speed = 0.0;
        (t.behind, t.sought, t.slow) = (false, None, None);
        let same_show = self.target.as_ref().is_some_and(|x| x.meta.id == t.party.media.meta_id);
        if t.party.hosting() && same_show {
            self.switch_party();
        }
    }

    fn switch_party(&mut self) {
        let Some(target) = self.target.clone() else { return };
        let (stream, at) = self.player.as_ref().map_or((None, 0.0), |s| (s.stream.clone(), s.snapshot.position));
        let speed = self.speed();
        let Some(t) = self.party.as_mut().filter(|t| t.party.hosting()) else { return };
        let media = media_of(&target, stream.as_ref());
        if media.key() == t.party.media.key() {
            return;
        }
        t.party.change_media(media.clone(), None);
        let playback = t.party.publish(false, (at * 1000.0) as i64, speed, false);
        self.party_call("update", json!({ "p_media": media, "p_playback": playback }));
        self.show_party();
    }

    fn open_party_media(&mut self) {
        self.view().set_open(false);
        if self.watching_party() {
            return;
        }
        let Some(t) = &self.party else { return };
        let media = t.party.media.clone();
        let (client, manifests, dir) = (self.client.clone(), self.state.manifests(), self.dir.clone());
        self.rt.spawn(async move {
            let meta = find_meta(&client, &manifests, &dir, &media.meta_type, &media.meta_id).await.ok();
            post(move |c| c.open_for_party(target_of(&media, meta)));
        });
    }

    fn open_for_party(&mut self, target: Target) {
        let key = target_key(&target);
        let Some(t) = self.party.as_ref().filter(|t| t.party.media.key() == key) else { return };
        if self.watching_party() {
            return;
        }
        if let Some(s) = t.party.shared.clone().filter(|s| s.media_key == key) {
            self.target = Some(target);
            self.stop_picking();
            return self.play(Stream {
                addon: s.addon_name,
                name: s.name.unwrap_or_default(),
                description: s.description.unwrap_or_default(),
                source: Source::Direct(s.url),
                filename: s.filename,
                binge_group: None,
                size: None,
                headers: s.headers.into_iter().collect(),
                subtitles: vec![],
            });
        }
        if self.choosing_for_party() {
            return;
        }
        if self.ui.get_page() == Page::Player {
            let same_show = self.target.as_ref().is_some_and(|x| x.meta.id == target.meta.id);
            if same_show && self.player.as_ref().is_some_and(|s| s.stream.is_some()) {
                return self.switch_to(target, None);
            }
            self.back();
        }
        self.open_streams(target, false);
    }

    fn party_publish(&mut self, paused: bool, position: f64, rate: f64, waiting: bool) {
        if let Some(p) = self.party.as_mut().and_then(|t| t.party.publish(paused, (position * 1000.0) as i64, rate, waiting)) {
            self.party_tell_state(p);
        }
    }

    fn party_tell_state(&mut self, p: Playback) {
        let gen_id = self.next_gen();
        let Some(t) = self.party.as_mut() else { return };
        t.tell("state", json!(p));
        t.save = gen_id;
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            post(move |c| {
                let Some(t) = c.party.as_ref().filter(|t| t.save == gen_id) else { return };
                let playback = json!(t.party.playback);
                c.party_call("update", json!({ "p_playback": playback }));
            });
        });
    }

    fn at_now(&self) -> f64 {
        let (Some(s), Some(t)) = (&self.player, &self.party) else { return 0.0 };
        let still = s.snapshot.paused || s.snapshot.buffering;
        s.snapshot.position + if still { 0.0 } else { t.heard.elapsed().as_secs_f64().min(1.0) * t.speed }
    }

    fn party_in_step(&self) -> bool {
        self.watching_party() && self.player.as_ref().is_some_and(|s| s.snapshot.loaded)
    }

    pub fn party_pause(&mut self, pause: bool) {
        if !self.party_in_step() {
            return;
        }
        let at = self.at_now();
        let Some(t) = self.party.as_mut() else { return };
        if t.party.can_control() {
            let rate = t.party.playback.as_ref().map_or(1.0, |p| p.rate);
            self.party_publish(pause, at, rate, false);
        } else if pause {
            t.behind = true;
        }
        self.show_party();
    }

    pub fn party_seek(&mut self, to: f64) -> bool {
        if !self.party_in_step() {
            return true;
        }
        let paused = self.ui.get_paused();
        let Some(t) = self.party.as_mut() else { return true };
        if t.party.can_control() {
            let (rate, waiting) = t.party.playback.as_ref().map_or((1.0, false), |p| (p.rate, p.waiting));
            t.sought = Some(Instant::now());
            self.party_publish(paused, to, rate, waiting);
            return true;
        }
        match party::own_seek((to * 1000.0) as i64, t.party.expected(0).unwrap_or(0), t.behind) {
            Own::Behind(_) => {
                t.behind = true;
                if t.party.playback.as_ref().is_some_and(|p| p.waiting) {
                    self.send(Command::Pause(false));
                }
                self.show_party();
                true
            }
            Own::CatchUp => {
                self.catch_up();
                false
            }
            Own::Blocked => {
                self.toast("Only the host can control playback");
                false
            }
        }
    }

    pub fn party_rate(&mut self, rate: f64) -> bool {
        if !self.party_in_step() {
            return true;
        }
        if self.party.as_ref().is_some_and(|t| !t.party.can_control()) {
            self.toast("Only the host can control playback");
            return false;
        }
        let (at, paused) = (self.at_now(), self.ui.get_paused());
        self.party_publish(paused, at, rate, false);
        true
    }

    fn catch_up(&mut self) {
        if let Some(t) = self.party.as_mut() {
            (t.behind, t.sought) = (false, None);
            t.fixed = Instant::now() - Duration::from_secs(1);
            self.party_follow();
            self.show_party();
        }
    }

    pub fn party_left_player(&mut self) {
        if !self.party_in_step() {
            return;
        }
        let at = self.at_now();
        let Some(t) = &self.party else { return };
        let key = t.party.media.key();
        let others = t.party.presence.values().any(|p| p.member_id != t.party.me && p.media_key.as_ref() == Some(&key) && p.status != Status::Browsing);
        let rate = t.party.playback.as_ref().map_or(1.0, |p| p.rate);
        if !others && t.party.can_control() {
            self.party_publish(true, at, rate, false);
        }
    }

    fn party_tick(&mut self) {
        if self.party.is_none() {
            return;
        }
        self.report_status();
        self.update_shared();
        self.party_follow();
        let Some(t) = self.party.as_mut() else { return };
        if t.checked.elapsed() >= Duration::from_millis(500) {
            t.checked = Instant::now();
            if let Some(p) = t.party.wait_for_all() {
                self.party_tell_state(p);
                self.show_party();
            }
        }
        let Some(t) = self.party.as_mut() else { return };
        if t.beat.elapsed() > Duration::from_secs(120) {
            t.beat = Instant::now();
            self.party_call("heartbeat", json!({}));
        }
        if self.party.as_ref().is_some_and(|t| t.drawn.elapsed() > Duration::from_secs(1)) {
            self.show_party();
        }
    }

    fn report_status(&mut self) {
        let key = self.target.as_ref().filter(|_| self.ui.get_page() == Page::Player && self.ui.get_player_error().is_empty()).map(target_key);
        let (loaded, buffering) = self.player.as_ref().map_or((false, false), |s| (s.snapshot.loaded, s.snapshot.buffering && !s.snapshot.ended));
        let (at, watching) = ((self.at_now() * 1000.0) as i64, self.watching_party());
        let Some(t) = self.party.as_mut() else { return };
        t.slow = if loaded && buffering { t.slow.or_else(|| Some(Instant::now())) } else { None };
        let gap = t.behind.then(|| t.party.expected(0).unwrap_or(at) - at).filter(|_| watching);
        let status = match &key {
            None => Status::Browsing,
            _ if !loaded || (buffering && t.party.presence.get(&t.party.me).is_some_and(|p| p.status == Status::Loading)) => Status::Loading,
            _ if gap.is_some() => Status::Behind,
            _ if t.slow.is_some_and(|s| s.elapsed() > Duration::from_secs(1)) => Status::Buffering,
            _ => Status::Ready,
        };
        let now = Presence { member_id: t.party.me.clone(), status, media_key: key, behind_ms: gap.map(|g| g.max(0) / 1000 * 1000) };
        if t.party.presence.get(&t.party.me) != Some(&now) {
            t.tell("status", json!(now));
            t.party.heard_status(now);
        }
    }

    fn party_follow(&mut self) {
        if !self.party_in_step() {
            return;
        }
        let at = (self.at_now() * 1000.0) as i64;
        let speed = self.speed();
        let (Some(t), Some(s)) = (self.party.as_mut(), self.player.as_ref()) else { return };
        let (paused, buffering, ended, duration) = (s.snapshot.paused, s.snapshot.buffering, s.snapshot.ended, (s.snapshot.duration * 1000.0) as i64);
        if ended || duration < 1000 {
            return;
        }
        let Some(playback) = t.party.playback.clone() else {
            if t.party.hosting() {
                self.party_publish(paused, at as f64 / 1000.0, speed, false);
            }
            return;
        };
        let expected = playback.position(t.party.clock.now(), duration);
        if t.behind {
            if party::caught_up(expected - at, !paused) {
                t.behind = false;
                self.toast("Back in sync with the party");
            } else {
                self.set_party_speed(playback.rate);
            }
            return;
        }
        if t.fixed.elapsed() < Duration::from_millis(500) {
            return;
        }
        if paused != playback.paused {
            t.fixed = Instant::now();
            return self.send(Command::Pause(playback.paused));
        }
        if buffering {
            return;
        }
        if let Some(since) = t.sought {
            if since.elapsed() < Duration::from_millis(2500) {
                return;
            }
            t.sought = None;
            if !paused {
                t.lead = (t.lead + expected - at).clamp(0, 3000);
            }
        }
        t.fixed = Instant::now();
        match party::fix(at, expected, &playback, t.nudging) {
            Fix::Seek(to) => {
                let to = if paused { to } else { to + t.lead };
                t.nudging = false;
                if to + 1000 < duration {
                    t.sought = Some(Instant::now());
                    self.move_to(to as f64 / 1000.0);
                }
                self.set_party_speed(playback.rate);
            }
            Fix::Speed(rate) => {
                t.nudging = true;
                self.set_party_speed(rate);
            }
            Fix::Fine => {
                t.nudging = false;
                self.set_party_speed(playback.rate);
            }
        }
    }

    fn set_party_speed(&mut self, rate: f64) {
        let Some(t) = self.party.as_mut() else { return };
        if (t.speed - rate).abs() > 0.001 {
            t.speed = rate;
            self.send(Command::Tune(vec![("speed", format!("{rate:.3}"))]));
        }
    }

    fn load_chat(&mut self) {
        let device = self.device();
        let (Some(t), Some(account)) = (&self.party, self.account.clone()) else { return };
        let id = t.party.id.clone();
        let after = t.chat.iter().filter_map(|l| l.id).max();
        let mut body = json!({ "p_party_id": id, "p_device_id": device });
        if let Some(after) = after {
            body["p_after"] = json!(after);
        }
        self.rt.spawn(async move {
            let got = account.party::<Value>("list_messages", body).await.unwrap_or_default();
            let all = got["messages"].as_array().cloned().unwrap_or_default();
            post(move |c| {
                if c.party.as_ref().is_some_and(|t| t.party.id == id) {
                    c.add_chat(all);
                }
            });
        });
    }

    fn add_chat(&mut self, all: Vec<Value>) {
        let watching = self.view().get_chatting();
        let Some(t) = self.party.as_mut() else { return };
        let mut new = 0;
        for v in all {
            let (Some(id), Some(body)) = (v["id"].as_i64(), text(&v, "body")) else { continue };
            if t.chat.iter().any(|l| l.id == Some(id)) {
                continue;
            }
            let mine = v["mine"] == true || text(&v, "member_id").as_ref() == Some(&t.party.me);
            let own = text(&v, "client_id").filter(|_| mine);
            let row = ChatRow { key: "".into(), name: text(&v, "name").unwrap_or_default().into(), color: hex(&text(&v, "avatar_color").unwrap_or_default()), body: body.into(), mine, failed: false };
            if let Some(line) = own.and_then(|k| t.chat.iter_mut().find(|l| l.id.is_none() && l.key == k)) {
                (line.id, line.row) = (Some(id), row);
            } else {
                new += i32::from(!mine);
                t.chat.push(Line { key: String::new(), id: Some(id), row });
            }
        }
        t.chat.sort_by_key(|l| l.id.unwrap_or(i64::MAX));
        let extra = t.chat.len().saturating_sub(HISTORY);
        t.chat.drain(..extra);
        if !watching {
            self.view().set_unread(self.view().get_unread() + new);
        }
        self.show_chat();
    }

    fn send_chat(&mut self, said: &str) {
        let body: String = said.trim().chars().take(MESSAGE).collect();
        let key = format!("oxide{:015x}", now_ms() as u64 ^ self.next_gen() << 48);
        let Some(t) = self.party.as_mut().filter(|_| !body.is_empty()) else { return };
        let me: Member = t.party.members.iter().find(|m| m.id == t.party.me).cloned().unwrap_or_default();
        let row = ChatRow { key: key.as_str().into(), name: me.display_name.into(), color: hex(&me.avatar_color.unwrap_or_default()), body: body.into(), mine: true, failed: false };
        t.chat.push(Line { key: key.clone(), id: None, row });
        self.deliver_chat(key);
    }

    fn retry_chat(&mut self, key: &str) {
        if let Some(l) = self.party.as_mut().and_then(|t| t.chat.iter_mut().find(|l| l.key == key && l.row.failed)) {
            l.row.failed = false;
            self.deliver_chat(key.to_string());
        }
    }

    fn deliver_chat(&mut self, key: String) {
        self.show_chat();
        let device = self.device();
        let (Some(t), Some(account)) = (&self.party, self.account.clone()) else { return };
        let Some(line) = t.chat.iter().find(|l| l.key == key) else { return };
        let id = t.party.id.clone();
        let body = json!({ "p_party_id": id, "p_device_id": device, "p_body": line.row.body.as_str(), "p_client_id": key });
        self.rt.spawn(async move {
            let sent = account.party::<Value>("send_message", body).await.ok().map(|v| v["message"].clone()).filter(Value::is_object);
            post(move |c| {
                let Some(t) = c.party.as_mut().filter(|t| t.party.id == id) else { return };
                match sent {
                    Some(mut v) => {
                        v["mine"] = json!(true);
                        v["client_id"] = json!(key);
                        c.add_chat(vec![v]);
                    }
                    None => {
                        if let Some(l) = t.chat.iter_mut().find(|l| l.key == key && l.id.is_none()) {
                            l.row.failed = true;
                        }
                        c.show_chat();
                    }
                }
            });
        });
    }

    fn show_chat(&self) {
        let rows: Vec<ChatRow> = self.party.iter().flat_map(|t| &t.chat).map(|l| l.row.clone()).collect();
        self.view().set_chat(ModelRc::new(VecModel::from(rows)));
    }

    pub fn show_party(&mut self) {
        let v = self.ui.global::<View>();
        v.set_active(self.party.is_some());
        let watching = self.watching_party();
        let can_share = self.sharable().is_some();
        let switch = self.target.as_ref().filter(|_| self.ui.get_page() == Page::Player && !watching).map(|t| media_of(t, None).label());
        let at = (self.at_now() * 1000.0) as i64;
        let v = self.ui.global::<View>();
        let Some(t) = self.party.as_mut() else {
            v.set_waiting("".into());
            v.set_gap("".into());
            v.set_unread(0);
            v.set_chat(ModelRc::default());
            return v.set_members(ModelRc::default());
        };
        t.drawn = Instant::now();
        let (p, key) = (&t.party, t.party.media.key());
        let names: Vec<&str> = p.holding_up().into_iter().filter(|id| *id != p.me).filter_map(|id| p.name(id)).collect();
        let held = p.playback.as_ref().is_some_and(|p| p.waiting) && watching;
        v.set_waiting(if !held { "".into() } else { match names[..] { [one] => format!("Waiting for {one}"), _ => "Waiting for everyone".into() } }.into());
        let gap = (t.behind && watching).then(|| party::rough_gap(p.expected(0).unwrap_or(at) - at) / 1000);
        v.set_gap(gap.map_or(String::new(), |g| format!("You're {} behind the party", if g < 60 { format!("{g} s") } else { format!("{} min", g / 60) })).into());
        v.set_code(party::spaced(&p.code).into());
        v.set_invite(party::invite(&p.code).into());
        v.set_title(p.media.label().into());
        v.set_seats(format!("{} of {} seats", p.members.len(), p.max).into());
        v.set_hosting(p.hosting());
        v.set_host_only(p.host_only);
        v.set_sharing(p.sharing);
        v.set_can_share(can_share);
        v.set_linked(p.connected);
        v.set_watching(watching);
        v.set_other(switch.filter(|_| p.hosting()).unwrap_or_default().into());
        let rows: Vec<PartyMember> = p
            .members
            .iter()
            .map(|m| {
                let seen = p.presence.get(&m.id);
                let status = match seen {
                    None => "Offline",
                    Some(s) if s.status == Status::Browsing => "Choosing a source",
                    Some(s) if s.media_key.as_ref() != Some(&key) => "Watching something else",
                    Some(s) => match s.status {
                        Status::Loading => "Loading",
                        Status::Buffering => "Buffering",
                        Status::Behind => "A little behind",
                        _ => "Watching",
                    },
                };
                let tags: Vec<&str> = [(m.id == p.me, "You"), (Some(&m.id) == p.host.as_ref(), "Host")].into_iter().filter(|t| t.0).map(|t| t.1).collect();
                PartyMember {
                    id: m.id.as_str().into(),
                    name: m.display_name.as_str().into(),
                    initial: m.display_name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
                    color: hex(m.avatar_color.as_deref().unwrap_or_default()),
                    status: tags.into_iter().chain([status]).collect::<Vec<_>>().join(" · ").into(),
                    removable: p.hosting() && m.id != p.me,
                }
            })
            .collect();
        if rows != t.members {
            v.set_members(ModelRc::new(VecModel::from(rows.clone())));
            t.members = rows;
        }
    }
}

impl Together {
    fn tell(&self, event: &str, v: Value) {
        let _ = self.say.send((event.to_string(), v));
    }

    fn introduce(&self) {
        let me = self.party.presence.get(&self.party.me).cloned().unwrap_or(Presence { member_id: self.party.me.clone(), ..Default::default() });
        self.tell("track", json!(me));
        self.tell("status", json!(me));
        if self.party.hosting() && self.sent.is_some() {
            self.tell("stream", json!({ "member_id": self.party.me, "stream": self.sent }));
        }
        if let Some(p) = &self.party.playback {
            self.tell("state", json!(p));
        }
    }
}
