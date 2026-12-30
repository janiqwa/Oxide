use crate::anime;
use crate::stream::Stream;
use reqwest::Client;
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::Duration;

const FILLER: [&str; 14] = ["the", "a", "an", "tv", "ova", "anime", "animation", "series", "movie", "complete", "us", "uk", "uncut", "remastered"];
const EXTRA: [&str; 19] = ["aka", "k", "full", "hd", "hevc", "hdr", "hdr10", "multi", "dual", "dub", "sub", "pl", "cz", "part", "partie", "premiere", "one", "vostfr", "season"];
const VIDEO: [&str; 5] = [".mkv", ".mp4", ".avi", ".ts", ".m4v"];
const SPLITS: [char; 7] = ['|', '/', '(', '~', '／', '｜', ':'];

pub struct Names {
    all: Vec<Vec<String>>,
    sure: bool,
}

fn fold(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'ą' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ę' | 'ě' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ī' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'ū' | 'ů' => 'u',
        'ç' | 'č' | 'ć' => 'c',
        'ñ' | 'ń' | 'ň' => 'n',
        'š' | 'ś' => 's',
        'ž' | 'ź' | 'ż' => 'z',
        'ý' => 'y',
        'ř' => 'r',
        'ł' => 'l',
        _ => c,
    }
}

fn split(text: &str) -> Vec<String> {
    let text: String = text.to_lowercase().chars().map(fold).filter(|c| !matches!(c, '\'' | '’' | '`')).collect();
    let text = text.replace('&', " and ");
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

fn latin(words: Vec<String>) -> Vec<String> {
    let plain = |w: &String| w.is_ascii();
    if words.iter().any(|w| plain(w) && w.chars().any(char::is_alphabetic)) { words.into_iter().filter(plain).collect() } else { words }
}

fn short(words: &[String]) -> String {
    words.iter().filter(|w| !FILLER.contains(&w.as_str())).map(String::as_str).collect()
}

fn digits(w: &str, most: usize) -> bool {
    !w.is_empty() && w.len() <= most && w.bytes().all(|b| b.is_ascii_digit())
}

fn year(w: &str) -> bool {
    w.len() == 4 && digits(w, 4) && (w.starts_with("19") || w.starts_with("20"))
}

fn episode(w: &str) -> bool {
    let numbers = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let season = w.strip_prefix('s').is_some_and(|r| r.split_once('e').map_or(numbers(r) && r.len() <= 2, |(s, e)| numbers(s) && e.starts_with(|c: char| c.is_ascii_digit())));
    season || w.split_once('x').is_some_and(|(s, e)| digits(s, 2) && digits(e, 3))
}

fn picture(w: &str) -> bool {
    matches!(w, "480p" | "576p" | "720p" | "1080p" | "1080i" | "2160p" | "4k")
}

fn without_brackets(text: &str) -> String {
    let mut depth = 0;
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '[' | '【' => depth += 1,
            ']' | '】' => {
                depth = (depth - 1).max(0);
                out.push(' ');
            }
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn titles(release: &str) -> Vec<Vec<String>> {
    let release = release.trim_end();
    let clean = without_brackets(VIDEO.iter().find_map(|v| release.strip_suffix(v)).unwrap_or(release));
    let mut out = vec![];
    for part in clean.split(SPLITS).flat_map(|p| p.split(" - ")) {
        let words = split(part);
        let cut = |w: &String| episode(w) || picture(w) || digits(w, 4) || matches!(w.as_str(), "season" | "episode" | "ep" | "saison" | "temporada" | "staffel");
        for at in (0..words.len()).filter(|i| cut(&words[*i])).chain([words.len()]) {
            let title = latin(words[..at].to_vec());
            if !title.is_empty() {
                out.push(title);
            }
            if words.get(at).is_some_and(|w| episode(w) || picture(w)) {
                break;
            }
        }
    }
    out
}

fn numbered(line: &str) -> bool {
    split(&without_brackets(line)).first().is_some_and(|w| episode(w) || digits(w, 3))
}

fn is_release(line: &str, file: bool) -> bool {
    let words = split(line);
    let named = |i: usize| words[..i].iter().any(|w| w.chars().any(char::is_alphabetic));
    let at = |f: fn(&str) -> bool| words.iter().position(|w| f(w)).is_some_and(named);
    let file = file || VIDEO.iter().any(|v| line.trim_end().to_lowercase().ends_with(v)) || line.matches('.').count() >= 3;
    at(episode) || (file && (at(year) || at(picture)))
}

impl Names {
    pub fn new(name: &str, others: &[String]) -> Self {
        let mut all: Vec<Vec<String>> = vec![];
        for n in std::iter::once(name).chain(others.iter().map(String::as_str)) {
            let whole = split(n);
            let main = split(n.split(['(', ':']).next().unwrap_or_default());
            let rest = n.split_once(':').map(|r| split(r.1)).filter(|r| r.len() > 2).unwrap_or_default();
            for w in [whole, main, rest] {
                if !w.is_empty() && !all.contains(&w) {
                    all.push(w);
                }
            }
        }
        all.sort_by_key(|n| std::cmp::Reverse(n.len()));
        Self { all, sure: !others.is_empty() }
    }

    fn fits(&self, title: &[String]) -> bool {
        let squeezed = short(title);
        self.all.iter().any(|name| {
            title == name.as_slice()
                || (!squeezed.is_empty() && squeezed == short(name))
                || (name.len() > 1 && title.windows(name.len()).any(|w| w == name.as_slice()))
                || (title.len() > 1 && name.starts_with(title))
        }) || self.only_names(title)
    }

    fn only_names(&self, title: &[String]) -> bool {
        let mut left = title.to_vec();
        for name in &self.all {
            while let Some(at) = left.windows(name.len()).position(|w| w == name.as_slice()) {
                left.drain(at..at + name.len());
            }
        }
        left.len() < title.len() && left.iter().all(|w| FILLER.contains(&w.as_str()) || EXTRA.contains(&w.as_str()))
    }

    fn check(&self, s: &Stream) -> Option<bool> {
        let file = s.filename.as_deref().map(|f| (f, true));
        let lines: Vec<&str> = file.into_iter().chain(s.description.lines().map(|l| (l, false))).filter(|(l, file)| is_release(l, *file)).map(|l| l.0).collect();
        let found: Vec<(bool, Vec<Vec<String>>)> = lines.into_iter().map(|l| (numbered(l), titles(l))).collect();
        let fits = found.iter().flat_map(|f| &f.1).any(|t| self.fits(t));
        (fits || found.iter().any(|(numbered, t)| !numbered && !t.is_empty())).then_some(fits)
    }

    pub fn sort<'a>(&self, streams: impl IntoIterator<Item = &'a Stream>) -> Vec<bool> {
        let checked: Vec<_> = streams.into_iter().map(|s| self.check(s)).collect();
        let trust = self.sure || checked.contains(&Some(true));
        checked.into_iter().map(|c| !trust || c != Some(false)).collect()
    }
}

async fn get(http: &Client, url: &str, query: &[(&str, &str)]) -> Option<Value> {
    let ask = http.get(url).query(query).header("Accept", "application/json").timeout(Duration::from_secs(5));
    ask.send().await.ok()?.error_for_status().ok()?.json().await.ok()
}

pub async fn look_up(http: &Client, id: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    let mut imdb = id.split(':').next().unwrap_or_default().to_string();
    if let Some((source, show, _)) = anime::episode(id) {
        let found = get(http, "https://api.ani.zip/mappings", &[(source, &show)]).await.unwrap_or_default();
        out.extend(found["titles"].as_object().into_iter().flatten().filter_map(|t| t.1.as_str()).map(str::to_string));
        imdb = found["mappings"]["imdb_id"].as_str().unwrap_or_default().into();
    }
    if imdb.strip_prefix("tt").is_some_and(|n| digits(n, 12)) {
        let ask = format!("SELECT DISTINCT ?n WHERE {{ ?i wdt:P345 \"{imdb}\". {{ ?i rdfs:label ?n }} UNION {{ ?i skos:altLabel ?n }} UNION {{ ?i wdt:P1476 ?n }} }}");
        let found = get(http, "https://query.wikidata.org/sparql", &[("query", &ask), ("format", "json")]).await.unwrap_or_default();
        out.extend(found["results"]["bindings"].as_array().into_iter().flatten().filter_map(|b| b["n"]["value"].as_str()).map(str::to_string));
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(name: &str) -> Stream {
        Stream::parse(&json!({"name": "[TB] Comet 1080p", "url": "https://x/a", "behaviorHints": {"filename": name}}), "A").unwrap()
    }

    fn told(text: &str) -> Stream {
        Stream::parse(&json!({"name": "[TB] Comet 1080p", "description": text, "url": "https://x/a"}), "A").unwrap()
    }

    fn keeps(name: &str, others: &[&str], s: Stream) -> bool {
        Names::new(name, &others.iter().map(|o| o.to_string()).collect::<Vec<_>>()).sort([&s])[0]
    }

    #[test]
    fn other_shows_are_found() {
        let shiki = |f: &str| keeps("Shiki", &["屍鬼"], file(f));
        for bad in [
            "The.World.Ends.with.You.The.Animation.S01E01.1080p.BluRay.Remux.AVC.Dual-Audio.FLAC2.0-Headpatter.mkv",
            "The.Exiled.Heavy.Knight.Knows.How.to.Game.the.System.S01E01.Im.Elymas.the.Heavy.Knight.1080p.CR.WEB-DL.AAC2.0.H.264-VARYG.mkv",
            "[SubsPlease] Shikimori's Not Just a Cutie - 01 (1080p) [ABCD1234].mkv",
            "Shikizakura.S01E01.1080p.mkv",
            "Aoki Shiki no Tomodachi S01E01.mkv",
        ] {
            assert!(!shiki(bad), "{bad}");
        }
        for good in ["Shiki.S01E01.1080p.BluRay.mkv", "[Group] Shiki - 01 (BD 1080p) [ABCD].mkv", "[Group] Shiki (Corpse Demon) - 01 [1080p].mkv", "Shiki 01 [720p].mkv", "屍鬼 Shiki S01E01.mkv", "S01E01.mkv", "01 [1080p].mkv", "[Group][Shiki][01][1080p].mkv", "Shiki.2010.S01.1080p.mkv", "01 - First Blood [1080p].mkv", "S01E01.First.Blood.1080p.mkv"] {
            assert!(shiki(good), "{good}");
        }
    }

    #[test]
    fn descriptions_count_too() {
        assert!(!keeps("Shiki", &["屍鬼"], told("📄 The.Exiled.Heavy.Knight.S01E01.1080p.mkv\n📹 avc | 🔊 AAC • 2.0\n👤 84 💾 1.4 GB")));
        assert!(keeps("Shiki", &["屍鬼"], told("📄 Shiki.S01E01.1080p.mkv\n👤 84")));
        assert!(keeps("Shiki", &["屍鬼"], told("1080p WEB-DL\n👤 84 💾 1.4 GB 🔎 NekoBT")));
        assert!(keeps("Shiki", &["屍鬼"], told("Shiki S01 Complete 1080p\nEpisode.Name.S01E01.mkv")));
    }

    #[test]
    fn odd_names_stay() {
        for (name, others, f) in [
            ("Money Heist", &["La casa de papel"][..], "La.Casa.de.Papel.S01E01.1080p.mkv"),
            ("1923", &["1923"], "1923.S01E01.1080p.mkv"),
            ("Blade Runner 2049", &["x"], "Blade.Runner.2049.2017.2160p.mkv"),
            ("2012", &["x"], "2012.2009.1080p.mkv"),
            ("The Office", &["x"], "The.Office.US.S02E01.mkv"),
            ("Marvel's Agents of S.H.I.E.L.D.", &["x"], "Marvels.Agents.of.S.H.I.E.L.D.S01E01.mkv"),
            ("Demon Slayer: Kimetsu no Yaiba", &["x"], "[A] Kimetsu no Yaiba - 01 [1080p].mkv"),
            ("Demon Slayer: Kimetsu no Yaiba", &["x"], "Demon.Slayer.S01E01.mkv"),
            ("Spider-Man: No Way Home", &["x"], "Spiderman.No.Way.Home.2021.1080p.mkv"),
            ("Pokémon", &["x"], "Pokemon.S01E01.mkv"),
            ("Law & Order", &["x"], "Law.and.Order.S01E01.mkv"),
            ("Mob Psycho 100", &["x"], "Mob.Psycho.100.S02E01.mkv"),
            ("Parasite", &["Gisaengchung"], "Parasite.A.K.A.Gisaengchung.2019.1080p.mkv"),
            ("Dune", &["Diuna"], "Diuna  Dune (2021) PL.avi"),
            ("Dune", &["x"], "Dune.Premiere.Partie.2021.1080p.mkv"),
            ("Shiki", &["x"], "https://a.b/Shiki/Shiki.S01E01.mkv"),
        ] {
            assert!(keeps(name, others, file(f)), "{f}");
        }
        assert!(!keeps("Dune", &["Dune: Part One"], file("Dune.Prophecy.S01E01.mkv")));
        assert!(!keeps("Dune", &["Dune: Part One"], file("Dune.Part.Two.2024.1080p.mkv")));
    }

    #[test]
    fn without_other_names_a_match_is_needed_first() {
        let (a, b) = (file("La.Casa.S01E01.mkv"), file("Shiki.S01E01.mkv"));
        assert_eq!(Names::new("Shiki", &[]).sort([&a]), [true]);
        assert_eq!(Names::new("Shiki", &[]).sort([&a, &b]), [false, true]);
    }

    #[tokio::test]
    #[ignore]
    async fn real_other_names() {
        let http = Client::builder().user_agent("NuvioRs/0.1").build().unwrap();
        assert!(look_up(&http, "tt6468322:1:1").await.iter().any(|n| n == "La casa de papel"));
        assert!(look_up(&http, "kitsu:5128:1").await.len() > 1);
    }
}
