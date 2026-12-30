use crate::core::{Core, now_ms, post, with};
use crate::{Page, SettingHit, Theme, ThemeColor, Tray};
use nuvio::discord::{self, Activity, Lobby, public_page, public_poster};
use nuvio::theme::{THEMES, colors, parse, write};
use nuvio::{finder, startup};
use slint::winit_030::WinitWindowAccessor;
use std::time::Duration;
use slint::{CloseRequestResponse, Color, ComponentHandle, ModelRc, VecModel};

fn color(rgb: u32) -> Color {
    Color::from_argb_encoded(0xff00_0000 | rgb)
}

pub fn open_window() {
    let mut ui = None;
    with(|c| ui = Some(c.ui.clone_strong()));
    let Some(ui) = ui else { return };
    let _ = ui.show();
    ui.window().with_winit_window(|w| {
        w.set_visible(true);
        w.set_minimized(false);
        w.focus_window();
    });
    with(Core::came_back);
}

impl Core {
    pub fn show_general(&mut self) {
        let s = &self.state;
        let c = colors(&s.theme);
        let theme = self.ui.global::<Theme>();
        theme.set_accent(color(c.accent));
        theme.set_bright(color(c.bright));
        theme.set_on(color(c.on));
        theme.set_bg(color(if s.black { 0 } else { 0x0d0d0d }));
        let picked = if s.theme.starts_with('#') { THEMES.len() } else { THEMES.iter().position(|t| t.0 == s.theme).unwrap_or(0) };
        self.ui.set_theme_picked(picked as i32);
        self.ui.set_theme_code(write(c.accent).into());
        theme.set_black(s.black);
        self.ui.set_pure_black(s.black);
        self.ui.set_top_nav(s.top_bar);
        self.ui.set_to_tray(s.tray);
        self.ui.set_discord(if s.no_discord { 2 } else { s.discord_no_titles as i32 });
        self.ui.set_discord_no_browsing(s.discord_no_browsing);
        self.ui.set_with_windows(startup::with_windows());
    }

    pub fn show_tray(&mut self) {
        if !self.state.tray {
            if let Some(tray) = self.tray.take() {
                let _ = tray.hide();
            }
            return;
        }
        if self.tray.is_some() {
            return;
        }
        let made = Tray::new().and_then(|tray| {
            tray.on_open(open_window);
            tray.on_quit(|| {
                let _ = slint::quit_event_loop();
            });
            tray.show().map(|()| tray)
        });
        match made {
            Ok(tray) => self.tray = Some(tray),
            Err(e) => {
                self.state.tray = false;
                self.toast(format!("Couldn't add the tray icon: {e}"));
            }
        }
    }

    fn pick_theme(&mut self, i: usize) {
        self.state.theme = THEMES.get(i).map_or_else(|| write(colors(&self.state.theme).accent), |t| t.0.to_string());
        self.save();
        self.show_general();
    }

    fn pick_color(&mut self, picked: Color, done: bool) {
        self.state.theme = write(picked.as_argb_encoded());
        if done {
            self.save();
        }
        self.show_general();
    }

    fn type_color(&mut self, text: &str) {
        match parse(text) {
            Some(rgb) => self.pick_color(color(rgb), true),
            None => self.toast("Enter a color like #1E88E5."),
        }
    }

    fn set_general(&mut self, what: &str, on: bool) {
        match what {
            "black" => self.state.black = on,
            "discord" => self.state.no_discord = !on,
            "discord-titles" => self.state.discord_no_titles = !on,
            "discord-browsing" => self.state.discord_no_browsing = !on,
            "topbar" => self.state.top_bar = on,
            "tray" => {
                self.state.tray = on;
                self.show_tray();
            }
            "start" => {
                if let Err(e) = startup::set_with_windows(on) {
                    self.toast(format!("Couldn't change that: {}", e.message()));
                }
            }
            _ => return,
        }
        self.save();
        self.show_general();
    }

    pub fn watch_presence(&self) {
        if std::env::var_os("NUVIO_RS_DATA").is_none() {
            let _ = startup::open_from_discord(discord::APP);
        }
        self.rt.spawn(discord::share(self.presence.subscribe(), |code| {
            let _ = slint::invoke_from_event_loop(move || {
                open_window();
                with(|c| c.join_from_discord(&code));
            });
        }));
        self.rt.spawn(async {
            loop {
                post(Core::show_presence);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    fn show_presence(&mut self) {
        let share = !self.state.no_discord && !self.hidden && !self.ui.get_pin_cover() && !(self.state.discord_no_browsing && self.ui.get_page() != Page::Player);
        let now = share.then(|| {
            let party = self.party.as_ref().filter(|t| !self.state.discord_no_titles && !self.state.discord_hidden.contains(&t.party.media.meta_id));
            Activity { party: party.map(|t| Lobby { id: t.party.id.clone(), code: t.party.code.clone(), size: t.party.members.len(), max: t.party.max }), ..self.doing() }
        });
        self.presence.send_if_modified(|old| {
            let same = match (&*old, &now) {
                (Some(a), Some(b)) => a.same(b),
                (a, b) => a.is_none() && b.is_none(),
            };
            if !same {
                *old = now;
            }
            !same
        });
    }

    fn doing(&self) -> Activity {
        let page = self.ui.get_page();
        let plain = |details: String| Activity { details, ..Default::default() };
        let listed = self.listed.as_ref().map(|t| (&t.meta, ["Picking a stream".into(), t.episode()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<String>>().join(", ")));
        let title = match page {
            Page::Details => self.detail.as_ref().map(|m| (m, m.release_info.clone().unwrap_or_default())),
            Page::Streams => listed,
            _ => None,
        };
        let private = |id: &str| self.state.discord_no_titles || self.state.discord_hidden.contains(id);
        if let Some((m, state)) = title.filter(|(m, _)| !private(&m.id)) {
            return Activity { state, image: public_poster(&m.id, m.poster.as_deref()), link: public_page(&m.id), ..plain(format!("Looking at {}", m.name)) };
        }
        match page {
            Page::Player => self.playing(self.target.as_ref().is_some_and(|t| private(&t.meta.id))).unwrap_or_else(|| plain("Watching something".into())),
            Page::Search => plain("Searching for something to watch".into()),
            Page::Library => plain("Browsing their library".into()),
            Page::Settings => plain("Changing settings".into()),
            Page::Downloads => plain("Browsing their downloads".into()),
            Page::Calendar => plain("Checking upcoming episodes".into()),
            Page::Grid | Page::Folder | Page::Person if self.state.discord_no_titles => plain("Browsing movies and shows".into()),
            Page::Grid => plain(format!("Browsing {}", self.ui.get_grid_title())),
            Page::Folder => plain(format!("Browsing {}", self.ui.get_folder_title())),
            Page::Person => plain(self.person.as_ref().map_or_else(|| "Browsing movies and shows".into(), |p| format!("Looking at {}", p.1))),
            _ => plain("Browsing movies and shows".into()),
        }
    }

    fn find_setting(&self, query: &str) {
        let hits: Vec<SettingHit> = finder::find(query)
            .into_iter()
            .map(|(page, title)| SettingHit { title: title.into(), page: finder::PAGES[page].into(), category: page as i32 })
            .collect();
        self.ui.set_setting_hits(ModelRc::new(VecModel::from(hits)));
    }

    fn close_to_tray(&mut self) -> bool {
        if self.tray.is_none() {
            return false;
        }
        if self.ui.get_page() == Page::Player {
            self.back();
        }
        self.save();
        self.hidden = true;
        self.ui.window().with_winit_window(|w| w.set_visible(false));
        true
    }

    fn came_back(&mut self) {
        if !std::mem::take(&mut self.hidden) {
            return;
        }
        self.opened = now_ms();
        self.refresh_shows();
        if self.update.is_none() {
            self.look_for_update();
        }
        if self.state.email.is_some() {
            self.sync();
        }
    }
}

pub fn connect(ui: &crate::App) {
    let themes: Vec<ThemeColor> = THEMES.iter().map(|t| ThemeColor { name: t.0.into(), color: color(t.1) }).collect();
    ui.set_themes(ModelRc::new(VecModel::from(themes)));
    ui.on_find_setting(|q| with(|c| c.find_setting(&q)));
    ui.on_pick_theme(|i| with(|c| c.pick_theme(i as usize)));
    ui.on_pick_color(|p, done| with(|c| c.pick_color(p, done)));
    ui.on_type_color(|t| with(|c| c.type_color(&t)));
    ui.on_set_general(|w, on| with(|c| c.set_general(&w, on)));
    ui.window().on_close_requested(|| {
        let mut stay = false;
        with(|c| stay = c.close_to_tray());
        if stay {
            return CloseRequestResponse::KeepWindowShown;
        }
        let _ = slint::quit_event_loop();
        CloseRequestResponse::HideWindow
    });
}
