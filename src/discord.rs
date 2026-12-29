use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};

pub const APP: &str = "1583224235155914804";
const IMAGES: &str = "https://raw.githubusercontent.com/janiqwa/Oxide/main/ui/img";
const HOME: &str = "https://github.com/janiqwa/Oxide";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lobby {
    pub id: String,
    pub code: String,
    pub size: usize,
    pub max: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activity {
    pub watching: bool,
    pub details: String,
    pub state: String,
    pub image: Option<String>,
    pub link: Option<String>,
    pub paused: Option<bool>,
    pub times: Option<(i64, i64)>,
    pub party: Option<Lobby>,
}

impl Activity {
    pub fn same(&self, other: &Self) -> bool {
        let close = match (self.times, other.times) {
            (Some(a), Some(b)) => (a.0 - b.0).abs() <= 2 && (a.1 - b.1).abs() <= 2,
            (a, b) => a == b,
        };
        close && Self { times: None, ..self.clone() } == Self { times: None, ..other.clone() }
    }

    fn json(&self, plain: bool) -> Value {
        let mut v = json!({ "type": 3 });
        for (key, text) in [("details", &self.details), ("state", &self.state)] {
            if let Some(text) = fit(text) {
                v[key] = json!(text);
            }
        }
        if let Some((start, end)) = self.times {
            v["timestamps"] = json!({ "start": start, "end": end });
        }
        if !plain {
            v["status_display_type"] = json!(if self.watching { 2 } else { 0 });
            v["assets"] = json!({ "large_image": self.image.clone().unwrap_or_else(|| format!("{IMAGES}/icon.png")), "large_text": "Oxide" });
            if let Some(paused) = self.paused {
                v["assets"]["small_image"] = json!(format!("{IMAGES}/discord-{}.png", if paused { "pause" } else { "play" }));
                v["assets"]["small_text"] = json!(if paused { "Paused" } else { "Playing" });
            }
            if let Some(link) = &self.link {
                v["details_url"] = json!(link);
            }
            match &self.party {
                Some(p) => {
                    v["party"] = json!({ "id": p.id, "size": [p.size.max(1), p.max.max(p.size)] });
                    v["secrets"] = json!({ "join": p.code });
                }
                None => v["buttons"] = json!([{ "label": "Get Oxide", "url": HOME }]),
            }
        }
        v
    }
}

fn fit(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut out: String = text.chars().take(128).collect();
    while out.encode_utf16().count() > 128 || (out.len() < text.len() && out.encode_utf16().count() > 127) {
        out.pop();
    }
    if out.len() < text.len() {
        out.push('…');
    }
    Some(format!("{out:<2}"))
}

fn on_imdb(id: &str) -> bool {
    id.strip_prefix("tt").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub fn public_page(id: &str) -> Option<String> {
    on_imdb(id).then(|| format!("https://www.imdb.com/title/{id}/"))
}

pub fn public_poster(id: &str, poster: Option<&str>) -> Option<String> {
    if on_imdb(id) {
        return Some(format!("https://images.metahub.space/poster/medium/{id}/img"));
    }
    poster.filter(|p| p.starts_with("https://image.tmdb.org/") && p.len() <= 256).map(Into::into)
}

fn pipe() -> String {
    std::env::var("NUVIO_RS_DISCORD").ok().filter(|_| cfg!(debug_assertions)).unwrap_or_else(|| r"\\.\pipe\discord-ipc-".into())
}

pub async fn share(wanted: watch::Receiver<Option<Activity>>, join: impl Fn(String) + Sync) {
    run(APP, pipe(), wanted, &join).await;
}

async fn run(app: &str, pipe: String, mut wanted: watch::Receiver<Option<Activity>>, join: &(impl Fn(String) + Sync)) {
    while wanted.wait_for(Option::is_some).await.is_ok() {
        let _ = publish(app, &pipe, &mut wanted, join).await;
        if wanted.borrow().is_some() {
            sleep(Duration::from_secs(15)).await;
        }
    }
}

fn open(pipe: &str) -> Result<NamedPipeClient> {
    (0..10).find_map(|i| ClientOptions::new().open(format!("{pipe}{i}")).ok()).ok_or_else(|| anyhow!("Discord isn't running"))
}

async fn write(to: &mut (impl AsyncWrite + Unpin), op: u32, body: &Value) -> Result<()> {
    let body = body.to_string();
    let mut frame = Vec::with_capacity(body.len() + 8);
    frame.extend(op.to_le_bytes());
    frame.extend((body.len() as u32).to_le_bytes());
    frame.extend(body.as_bytes());
    to.write_all(&frame).await?;
    Ok(to.flush().await?)
}

async fn read(from: &mut (impl AsyncRead + Unpin)) -> Result<(u32, Value)> {
    let (op, size) = (from.read_u32_le().await?, from.read_u32_le().await?);
    if size > 1 << 20 {
        bail!("Discord sent too much");
    }
    let mut body = vec![0; size as usize];
    from.read_exact(&mut body).await?;
    Ok((op, serde_json::from_slice(&body)?))
}

async fn hear(inbox: &mut mpsc::Receiver<(u32, Value)>, to: &mut (impl AsyncWrite + Unpin), join: &(impl Fn(String) + Sync)) -> Result<Value> {
    loop {
        match inbox.recv().await {
            Some((1, v)) if v["cmd"] == "DISPATCH" && v["evt"] == "ACTIVITY_JOIN" => {
                if let Some(code) = v["data"]["secret"].as_str() {
                    join(code.to_string());
                }
            }
            Some((1, v)) => return Ok(v),
            Some((3, v)) => write(to, 4, &v).await?,
            Some((4, _)) => {}
            _ => bail!("Discord closed the connection"),
        }
    }
}

async fn publish(app: &str, pipe: &str, wanted: &mut watch::Receiver<Option<Activity>>, join: &(impl Fn(String) + Sync)) -> Result<()> {
    let (mut from, mut to) = tokio::io::split(open(pipe)?);
    let (tell, mut inbox) = mpsc::channel(8);
    let reader = tokio::spawn(async move {
        while let Ok(frame) = read(&mut from).await {
            if tell.send(frame).await.is_err() {
                break;
            }
        }
    });
    let got = async {
        let wait = Duration::from_secs(10);
        write(&mut to, 0, &json!({ "v": 1, "client_id": app })).await?;
        timeout(wait, hear(&mut inbox, &mut to, join)).await??;
        write(&mut to, 1, &json!({ "cmd": "SUBSCRIBE", "evt": "ACTIVITY_JOIN", "nonce": "join" })).await?;
        timeout(wait, hear(&mut inbox, &mut to, join)).await??;
        let mut count = 0;
        loop {
            let now = wanted.borrow_and_update().clone();
            for plain in [false, true] {
                count += 1;
                let activity = now.as_ref().map(|a| a.json(plain));
                write(&mut to, 1, &json!({ "cmd": "SET_ACTIVITY", "args": { "pid": std::process::id(), "activity": activity }, "nonce": count.to_string() })).await?;
                if timeout(wait, hear(&mut inbox, &mut to, join)).await??["evt"] != "ERROR" {
                    break;
                }
            }
            if now.is_none() {
                return Ok(());
            }
            sleep(Duration::from_secs(4)).await;
            loop {
                tokio::select! {
                    changed = wanted.changed() => break changed?,
                    heard = hear(&mut inbox, &mut to, join) => { heard?; }
                }
            }
        }
    }
    .await;
    reader.abort();
    got
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    #[test]
    fn text_fits_what_discord_takes() {
        assert_eq!(fit("  "), None);
        assert_eq!(fit("X").unwrap(), "X ");
        assert_eq!(fit(&"é".repeat(128)).unwrap().chars().count(), 128);
        let long = fit(&"😀".repeat(100)).unwrap();
        assert!(long.ends_with('…') && long.encode_utf16().count() <= 128);
    }

    #[test]
    fn only_public_posters_are_sent() {
        assert_eq!(public_poster("tt0903747", Some("https://x.com/secret-key/p.jpg")).unwrap(), "https://images.metahub.space/poster/medium/tt0903747/img");
        assert_eq!(public_poster("kitsu:1", Some("https://x.com/secret-key/p.jpg")), None);
        assert_eq!(public_poster("tt/../x", None), None);
        assert_eq!((public_page("tt1").unwrap().as_str(), public_page("kitsu:1"), public_page("tt")), ("https://www.imdb.com/title/tt1/", None, None));
        assert!(public_poster("tmdb:1", Some("https://image.tmdb.org/t/p/w500/a.jpg")).is_some());
    }

    #[test]
    fn small_time_drift_is_not_a_change() {
        let a = |at| Activity { details: "Dune".into(), times: Some((at, at + 100)), ..Default::default() };
        assert!(a(10).same(&a(12)) && !a(10).same(&a(20)));
        assert!(!a(10).same(&Activity { times: None, ..a(10) }));
    }

    #[test]
    fn the_plain_version_drops_the_extras() {
        let a = Activity { watching: true, details: "Dune".into(), link: public_page("tt1"), paused: Some(true), ..Default::default() };
        let (full, plain) = (a.json(false), a.json(true));
        assert_eq!((&full["details_url"], &full["assets"]["small_text"]), (&json!("https://www.imdb.com/title/tt1/"), &json!("Paused")));
        assert_eq!(plain, json!({ "type": 3, "details": "Dune" }));
    }

    async fn next(pipe: &mut NamedPipeServer) -> Value {
        read(pipe).await.unwrap().1
    }

    #[tokio::test]
    async fn talks_to_discord() {
        let pipe = format!(r"\\.\pipe\oxide-test-{}-", std::process::id());
        let mut server = ServerOptions::new().create(format!("{pipe}0")).unwrap();
        let lobby = Lobby { id: "p".into(), code: "ABC234".into(), size: 1, max: 3 };
        let (tell, wanted) = watch::channel(Some(Activity { watching: true, details: "Dune".into(), party: Some(lobby), ..Default::default() }));
        let (joined, mut code) = mpsc::unbounded_channel();
        tokio::spawn(async move { run("42", pipe, wanted, &|c| joined.send(c).unwrap()).await });
        server.connect().await.unwrap();
        assert_eq!(next(&mut server).await["client_id"], "42");
        write(&mut server, 1, &json!({ "cmd": "DISPATCH", "evt": "READY" })).await.unwrap();
        assert_eq!(next(&mut server).await["evt"], "ACTIVITY_JOIN");
        write(&mut server, 1, &json!({ "cmd": "SUBSCRIBE", "evt": null })).await.unwrap();
        let first = next(&mut server).await;
        assert_eq!((&first["cmd"], &first["args"]["activity"]["details"]), (&json!("SET_ACTIVITY"), &json!("Dune")));
        assert!(first["args"]["activity"]["assets"].is_object());
        assert_eq!((&first["args"]["activity"]["secrets"]["join"], &first["args"]["activity"]["party"]["size"]), (&json!("ABC234"), &json!([1, 3])));
        assert!(first["args"]["activity"]["buttons"].is_null());
        write(&mut server, 1, &json!({ "cmd": "DISPATCH", "evt": "ACTIVITY_JOIN", "data": { "secret": "XYZ789" } })).await.unwrap();
        assert_eq!(code.recv().await.unwrap(), "XYZ789");
        write(&mut server, 1, &json!({ "evt": "ERROR" })).await.unwrap();
        assert!(next(&mut server).await["args"]["activity"]["assets"].is_null());
        write(&mut server, 1, &json!({ "evt": null })).await.unwrap();
        write(&mut server, 3, &json!({ "n": 7 })).await.unwrap();
        assert_eq!(read(&mut server).await.unwrap(), (4, json!({ "n": 7 })));
        tell.send_replace(None);
        assert!(next(&mut server).await["args"]["activity"].is_null());
    }
}
