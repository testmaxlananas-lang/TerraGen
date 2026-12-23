//! Téléchargements : débit réglé sur ce que chaque serveur accepte, reprises, et cache disque vérifié.

use crate::{Result, job, paths, trace};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const MAX_BODY: u64 = 200 << 20;
/// Essais après une coupure ou une réponse abîmée.
const TRIES: u32 = 3;
/// Temps accordé à une demande que le serveur refuse par surcharge, d'un refus à l'autre.
const PATIENCE: Duration = Duration::from_secs(120);

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        // Pas de durée totale : une connexion lente finit son fichier, une connexion muette est relancée.
        .timeout_per_read(Some(Duration::from_secs(30)))
        // Le code et `Retry-After` se lisent ici, pas dans une erreur.
        .http_status_as_error(false)
        .user_agent(concat!("terragen/", env!("CARGO_PKG_VERSION")))
        // Trois par défaut : au-delà, chaque demande renégociait sa connexion.
        .max_idle_connections(32)
        .max_idle_connections_per_host(8)
        .build()
        .into()
});

/// Octets reçus depuis le lancement, et demandes en cours.
static RECEIVED: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

pub fn traffic() -> (u64, usize) {
    (RECEIVED.load(Ordering::Relaxed), ACTIVE.load(Ordering::Relaxed))
}

/// Compte une demande tant qu'elle existe, même si elle échoue.
struct Active;

impl Active {
    fn new() -> Self {
        ACTIVE.fetch_add(1, Ordering::Relaxed);
        Active
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Demandes simultanées, et attente maximale d'une réponse.
fn rule(host: &str) -> (usize, Duration) {
    let (parallel, seconds) = match host {
        "data.geopf.fr" => (6, 120),
        "opendata.paris.fr" => (3, 60),
        "api.panoramax.xyz" => (4, 60),
        h if h.contains("overpass") || h == "maps.mail.ru" => (2, 25),
        _ => (8, 60),
    };
    (parallel, Duration::from_secs(seconds))
}

/// Quota mesuré d'un serveur : départs d'affilée, puis par seconde. Au-delà, il impose trente secondes de pause.
fn quota(host: &str) -> Option<(f64, f64)> {
    (host == "panoramax.openstreetmap.fr").then_some((58., 1.))
}

/// Silence au bout duquel une demande est envoyée une seconde fois. L'IGN répond en quelques secondes, mais laisse
/// parfois une image deux minutes sans réponse alors que les autres arrivent.
fn silence(host: &str) -> Option<Duration> {
    (host == "data.geopf.fr").then_some(Duration::from_secs(12))
}

/// Rythme accepté par un serveur : ralenti à chaque refus, repris peu à peu.
struct Host {
    busy: usize,
    limit: usize,
    most: usize,
    /// Écart entre deux départs.
    gap: Duration,
    next: Instant,
    /// Dernier ralentissement : les refus de demandes déjà parties ne comptent qu'une fois.
    slowed: Option<Instant>,
    refusals: u32,
    good: usize,
    /// Dernière demande abandonnée après plusieurs essais.
    down: Option<Instant>,
    /// Départs encore permis par le quota, à la date de `filled`.
    stock: f64,
    filled: Instant,
}

static HOSTS: LazyLock<Mutex<HashMap<String, Host>>> = LazyLock::new(Mutex::default);
static FREED: Condvar = Condvar::new();

impl Host {
    fn new(most: usize) -> Host {
        Host {
            busy: 0,
            limit: most,
            most,
            gap: Duration::ZERO,
            next: Instant::now(),
            slowed: None,
            refusals: 0,
            good: 0,
            down: None,
            stock: f64::MAX,
            filled: Instant::now(),
        }
    }

    /// Prend une place, ou rend l'attente avant de réessayer.
    fn admit(&mut self, quota: Option<(f64, f64)>, now: Instant) -> std::result::Result<(), Duration> {
        let mut wait = self.next.saturating_duration_since(now);
        if let Some((burst, rate)) = quota {
            self.stock = (self.stock + now.saturating_duration_since(self.filled).as_secs_f64() * rate).min(burst);
            self.filled = now;
            wait = wait.max(Duration::from_secs_f64((1. - self.stock).max(0.) / rate));
        }
        if self.busy >= self.limit || wait > Duration::ZERO {
            return Err(wait);
        }
        self.busy += 1;
        self.stock -= 1.;
        self.next = now + self.gap;
        Ok(())
    }

    fn accept(&mut self) {
        self.refusals = 0;
        self.down = None;
        self.good += 1;
        self.gap = if self.gap < Duration::from_millis(20) { Duration::ZERO } else { self.gap.mul_f64(0.95) };
        if self.good >= 4 * self.limit {
            self.good = 0;
            self.limit = (self.limit + 1).min(self.most);
        }
    }

    /// `sent` : départ de la demande refusée. `asked` : pause demandée par le serveur.
    fn refuse(&mut self, sent: Instant, now: Instant, asked: Option<Duration>) {
        self.good = 0;
        if self.slowed.is_none_or(|t| sent > t) {
            self.slowed = Some(now);
            self.stock = 0.;
            self.filled = now;
            self.refusals += 1;
            self.limit = self.limit.div_ceil(2);
            self.gap = (self.gap * 2).clamp(Duration::from_millis(100), Duration::from_secs(2));
            self.next = self.next.max(now + Duration::from_millis(250 << self.refusals.min(7)));
        }
        self.next = self.next.max(now + asked.unwrap_or_default());
    }
}

/// Place occupée chez un serveur, rendue à la fin de la demande.
struct Slot(String);

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(h) = lock(&HOSTS).get_mut(&self.0) {
            h.busy -= 1;
        }
        FREED.notify_all();
    }
}

fn admit(hosts: &mut HashMap<String, Host>, host: &str) -> std::result::Result<Slot, Duration> {
    let h = hosts.entry(host.to_string()).or_insert_with(|| Host::new(rule(host).0));
    h.admit(quota(host), Instant::now()).map(|()| Slot(host.to_string()))
}

fn enter(host: &str) -> Slot {
    loop {
        job::check();
        let mut hosts = lock(&HOSTS);
        match admit(&mut hosts, host) {
            Ok(slot) => return slot,
            Err(wait) => {
                let wait = wait.clamp(Duration::from_millis(5), Duration::from_millis(100));
                let _ = FREED.wait_timeout(hosts, wait);
            }
        }
    }
}

const BROKEN: &str = "réponse coupée";

struct Answer {
    status: u16,
    pause: Option<Duration>,
    body: Vec<u8>,
}

/// `taken` : une demande jumelle a déjà commencé à recevoir la réponse.
fn exchange(
    url: &str,
    form: Option<&str>,
    wait: Duration,
    token: Option<&job::Token>,
    taken: &AtomicBool,
) -> std::result::Result<Answer, String> {
    let _active = Active::new();
    let source = trace::source(url);
    let start = Instant::now();
    let sent = match form {
        None => AGENT.get(url).config().timeout_recv_response(Some(wait)).build().call(),
        Some(data) => {
            AGENT.post(url).config().timeout_recv_response(Some(wait)).build().send_form([("data", data)])
        }
    };
    let took = start.elapsed().as_secs_f64();
    let mut response = match sent {
        Ok(r) => r,
        Err(e) => {
            trace::record(&format!("attente {source} (coupure)"), took, 0, false);
            return Err(e.to_string());
        }
    };
    let status = response.status().as_u16();
    let good = status == 200;
    // Une date est aussi permise, mais aucun de ces serveurs n'en envoie : le recul habituel suffit alors.
    let header = |k: &str| response.headers().get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok());
    let pause = header("retry-after").map(Duration::from_secs);
    let name = match pause {
        _ if good => format!("attente {source}"),
        Some(p) => format!("attente {source} (HTTP {status}, pause {} s)", p.as_secs()),
        None => format!("attente {source} (HTTP {status})"),
    };
    if good && taken.swap(true, Ordering::Relaxed) {
        trace::record(&format!("{name} (devancée)"), took, 0, true);
        return Err("devancée".into());
    }
    trace::record(&name, took, 0, good);
    let start = Instant::now();
    let mut body = Vec::with_capacity(header("content-length").unwrap_or(0).min(MAX_BODY) as usize);
    // Lue jusqu'au bout même en cas de refus : la connexion resservira.
    let mut reader = response.body_mut().with_config().limit(MAX_BODY).reader();
    let mut part = vec![0; 1 << 16];
    let read = loop {
        if token.is_some_and(job::Token::cancelled) {
            break Err("annulé".to_string());
        }
        match reader.read(&mut part) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                RECEIVED.fetch_add(n as u64, Ordering::Relaxed);
                body.extend_from_slice(&part[..n]);
            }
            Err(e) => break Err(e.to_string()),
        }
    };
    if good {
        trace::record(&format!("corps {source}"), start.elapsed().as_secs_f64(), body.len(), read.is_ok());
    }
    match read {
        Err(e) if good => Err(format!("{BROKEN} : {e}")),
        read => read.map(|()| Answer { status, pause, body }),
    }
}

/// Une demande, sans reprise. Elle se fait dans un fil à part : une annulation n'attend pas la réponse du serveur,
/// et ce fil s'arrête de lui-même sans rien écrire. Après `silence`, une seconde demande identique part si le serveur
/// a une place libre ; la première qui répond l'emporte.
fn send(url: &str, form: Option<&str>, slot: Slot, silence: Option<Duration>) -> std::result::Result<Answer, String> {
    let (host, wait) = (slot.0.clone(), rule(&slot.0).1);
    let (tx, rx) = channel();
    let taken = Arc::new(AtomicBool::new(false));
    let start = |slot: Slot| {
        let (url, form, token) = (url.to_string(), form.map(str::to_string), job::current());
        let (tx, taken) = (tx.clone(), taken.clone());
        std::thread::spawn(move || {
            let answer = exchange(&url, form.as_deref(), wait, token.as_ref(), &taken);
            drop(slot);
            let _ = tx.send(answer);
        })
    };
    let (began, mut second) = (Instant::now(), silence);
    let mut asked = vec![start(slot)];
    let mut answered = 0;
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(answer) => {
                answered += 1;
                // Un refus n'arrête pas l'autre demande ; une réponse commencée, elle, l'a déjà écartée.
                let last = match &answer {
                    Ok(a) => a.status == 200,
                    Err(e) => e.starts_with(BROKEN),
                };
                if last || answered == asked.len() {
                    return answer;
                }
            }
            Err(_) => {
                job::check();
                // Relu une fois : la réponse peut être arrivée juste avant la fin du fil.
                if asked.iter().all(|t| t.is_finished()) {
                    return rx.try_recv().unwrap_or_else(|_| Err("téléchargement interrompu".into()));
                }
            }
        }
        if second.is_some_and(|s| began.elapsed() >= s) && !taken.load(Ordering::Relaxed) {
            let slot = admit(&mut lock(&HOSTS), &host);
            if let Ok(slot) = slot {
                asked.push(start(slot));
                second = None;
            }
        }
    }
}

/// Ce qu'on attend d'une réponse ; une page d'erreur envoyée avec un code 200 n'entre jamais dans le cache.
#[derive(Clone, Copy)]
pub enum Kind {
    Json,
    Image,
    /// Nombre exact d'octets.
    Raw(usize),
    Any,
}

impl Kind {
    fn check(self, data: &[u8]) -> std::result::Result<(), String> {
        let good = match self {
            Kind::Json => serde_json::from_slice::<serde::de::IgnoredAny>(data).is_ok(),
            Kind::Image => data.starts_with(b"\xff\xd8\xff") || data.starts_with(b"\x89PNG"),
            Kind::Raw(size) => data.len() == size,
            Kind::Any => true,
        };
        if good {
            return Ok(());
        }
        let text: String = String::from_utf8_lossy(&data[..data.len().min(300)]).chars().filter(|c| !c.is_control()).collect();
        // L'IGN décrit certaines erreurs en XML avec un code 200.
        Err(if text.trim_start().starts_with('<') { format!("erreur du serveur : {text}") } else { "réponse incomplète".into() })
    }
}

pub fn host_of(url: &str) -> &str {
    url.split("://").nth(1).unwrap_or(url).split(['/', '?']).next().unwrap_or("")
}

/// Télécharge, en reprenant ce qui peut l'être. `form` : données d'une demande POST.
fn transfer(url: &str, form: Option<&str>, kind: Kind) -> Result<Vec<u8>> {
    let host = host_of(url);
    let (mut broken, mut refused) = (0, None);
    loop {
        let slot = enter(host);
        let sent = Instant::now();
        let error = match send(url, form, slot, silence(host)) {
            Ok(a) if a.status == 200 => match kind.check(&a.body) {
                Ok(()) => {
                    lock(&HOSTS).get_mut(host).into_iter().for_each(Host::accept);
                    return Ok(a.body);
                }
                // Une erreur décrite par le serveur reviendrait à l'identique.
                Err(e) if e.starts_with("erreur") => return Err(e.into()),
                Err(e) => e,
            },
            Ok(a) if matches!(a.status, 429 | 503) => {
                let now = Instant::now();
                lock(&HOSTS).get_mut(host).into_iter().for_each(|h| h.refuse(sent, now, a.pause));
                let since = *refused.get_or_insert(now);
                if now - since + a.pause.unwrap_or_default() > PATIENCE {
                    return Err(format!("{host} est saturé (HTTP {})", a.status).into());
                }
                continue;
            }
            Ok(a) if a.status < 500 && a.status != 408 => return Err(format!("{host} : HTTP {}", a.status).into()),
            Ok(a) => format!("{host} : HTTP {}", a.status),
            Err(e) => format!("{host} : {e}"),
        };
        broken += 1;
        // Un serveur qui vient de tomber n'a droit qu'à un essai : chacun peut coûter une minute.
        let down = lock(&HOSTS).get(host).is_some_and(|h| h.down.is_some_and(|t| t.elapsed() < Duration::from_secs(120)));
        if broken >= TRIES || down {
            lock(&HOSTS).get_mut(host).into_iter().for_each(|h| h.down = Some(Instant::now()));
            return Err(format!("téléchargement impossible : {error}").into());
        }
        let until = Instant::now() + Duration::from_millis(500 << broken);
        while Instant::now() < until {
            job::check();
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

pub fn download(url: &str, kind: Kind) -> Result<Vec<u8>> {
    transfer(url, None, kind)
}

/// Envoie `data` une seule fois : l'appelant a d'autres serveurs sous la main.
pub fn post(url: &str, data: &str) -> Result<Vec<u8>> {
    let (host, slot) = (host_of(url), enter(host_of(url)));
    let sent = Instant::now();
    let a = send(url, Some(data), slot, None)?;
    match a.status {
        200 => {
            lock(&HOSTS).get_mut(host).into_iter().for_each(Host::accept);
            Ok(a.body)
        }
        status => {
            if matches!(status, 429 | 503 | 504) {
                lock(&HOSTS).get_mut(host).into_iter().for_each(|h| h.refuse(sent, Instant::now(), a.pause));
            }
            Err(format!("{host} : HTTP {status}").into())
        }
    }
}

/// Écrit un fichier d'un bloc, pour ne jamais en laisser un à moitié écrit.
pub fn save(path: &Path, data: &[u8]) -> Result<()> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(path.parent().ok_or("chemin sans dossier")?)?;
    // Ni deux fils, ni deux fenêtres de TerraGen ne partagent ce nom.
    let tmp = path.with_extension(format!("{}-{}.tmp", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
    let written = std::fs::write(&tmp, data).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// En-tête d'un fichier du cache : version, taille et somme de contrôle du contenu.
const MAGIC: &[u8; 4] = b"TGC2";

fn seal(data: &[u8]) -> [u8; 12] {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    let mut head = [0; 12];
    head[..8].copy_from_slice(&(data.len() as u64).to_le_bytes());
    head[8..].copy_from_slice(&crc.sum().to_le_bytes());
    head
}

fn pack(data: &[u8]) -> Vec<u8> {
    [MAGIC, &seal(data)[..], data].concat()
}

fn unpack(mut file: Vec<u8>) -> Option<Vec<u8>> {
    let good = file.get(..4)? == MAGIC && file.get(4..16)? == seal(&file[16..]);
    good.then(|| file.split_off(16))
}

fn name(key: &str) -> String {
    Sha1::digest(key).iter().map(|b| format!("{b:02x}")).collect()
}

fn place(key: &str) -> PathBuf {
    paths::cache_dir().join("v2").join(name(key))
}

/// Fichier des versions 0.1, sans contrôle : repris s'il est valable, pour ne rien retélécharger.
fn legacy(key: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    paths::cache_dir().join(format!("{:016x}", hasher.finish()))
}

/// Contenu du cache pour `key`, sinon celui que rend `load`. Deux demandes simultanées n'en font qu'une.
pub fn cached(key: &str, valid: &dyn Fn(&[u8]) -> bool, load: impl FnOnce() -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    static FLIGHTS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = LazyLock::new(Mutex::default);
    let path = place(key);
    let read = || std::fs::read(&path).ok().and_then(unpack);
    if let Some(data) = read() {
        return Ok(data);
    }
    let flight = lock(&FLIGHTS).entry(path.clone()).or_default().clone();
    let result = {
        let _turn = lock(&flight);
        if let Some(data) = read() {
            return Ok(data);
        }
        let old = legacy(key);
        match std::fs::read(&old).ok().filter(|d| valid(d)) {
            Some(data) => {
                if save(&path, &pack(&data)).is_ok() {
                    let _ = std::fs::remove_file(&old);
                }
                Ok(data)
            }
            None => load().and_then(|data| {
                save(&path, &pack(&data))?;
                Ok(data)
            }),
        }
    };
    lock(&FLIGHTS).remove(&path);
    result
}

/// Télécharge une ressource, avec cache disque.
pub fn fetch(url: &str, kind: Kind) -> Result<Vec<u8>> {
    cached(url, &|d| kind.check(d).is_ok(), || download(url, kind))
}

/// Écrit un texte libre dans une adresse.
pub fn escape(text: &str) -> String {
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"-_.~".contains(b);
    text.bytes().map(|b| if plain(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    /// Petit serveur local ; `answer` reçoit le numéro de la demande et rend l'en-tête et le corps.
    fn serve(answer: impl Fn(usize) -> (String, Vec<u8>) + Send + Sync + 'static) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let (seen, answer) = (count.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let (seen, answer) = (seen.clone(), answer.clone());
                std::thread::spawn(move || {
                    let mut head = [0; 4096];
                    let _ = stream.read(&mut head);
                    let (line, body) = answer(seen.fetch_add(1, Ordering::SeqCst));
                    let head = format!("Content-Length: {}\r\nConnection: close", body.len());
                    let _ = write!(stream, "HTTP/1.1 {line}\r\n{head}\r\n\r\n");
                    let _ = stream.write_all(&body);
                });
            }
        });
        (url, count)
    }

    #[test]
    fn un_refus_attend_puis_aboutit() {
        let (url, count) = serve(|k| match k {
            0 => ("429 Too Many Requests\r\nRetry-After: 1".into(), b"trop".to_vec()),
            1..4 => ("503 Service Unavailable".into(), vec![]),
            _ => ("200 OK".into(), b"[1]".to_vec()),
        });
        let start = Instant::now();
        assert_eq!(download(&url, Kind::Json).unwrap(), b"[1]");
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert_eq!(count.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn une_page_d_erreur_n_est_pas_une_reponse() {
        let (url, count) = serve(|_| ("200 OK".into(), b"<ServiceException>couche inconnue</ServiceException>".to_vec()));
        for kind in [Kind::Json, Kind::Image, Kind::Raw(12)] {
            assert!(download(&url, kind).unwrap_err().to_string().contains("couche inconnue"));
        }
        assert_eq!(count.load(Ordering::SeqCst), 3);
        let (url, count) = serve(|_| ("404 Not Found".into(), vec![]));
        assert!(download(&url, Kind::Any).is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // Une réponse tronquée, elle, se redemande.
        let (url, _) = serve(|k| ("200 OK".into(), vec![0; if k == 0 { 3 } else { 8 }]));
        assert_eq!(download(&url, Kind::Raw(8)).unwrap().len(), 8);
    }

    /// Un serveur muet n'empêche pas d'annuler tout de suite, et rien n'est écrit.
    #[test]
    fn annuler_n_attend_pas_le_serveur() {
        let (url, _) = serve(|_| {
            std::thread::sleep(Duration::from_secs(5));
            ("200 OK".into(), vec![1])
        });
        let token = job::Token::default();
        let (later, start) = (token.clone(), Instant::now());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            later.cancel();
        });
        let key = format!("{url}/muet");
        assert!(matches!(job::run(token, || fetch(&key, Kind::Any)), job::Outcome::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!place(&key).exists());
    }

    /// Une demande restée muette est doublée une seule fois, et la première réponse suffit.
    #[test]
    fn une_demande_muette_est_doublee() {
        let (url, count) = serve(|k| {
            std::thread::sleep(Duration::from_millis(if k == 0 { 3000 } else { 0 }));
            ("200 OK".into(), vec![k as u8])
        });
        let ask = |silence| send(&url, None, enter(host_of(&url)), silence).unwrap().body;
        let start = Instant::now();
        assert_eq!(ask(Some(Duration::from_millis(200))), [1]);
        assert!(start.elapsed() < Duration::from_secs(2));
        // Une réponse rapide n'est pas doublée.
        assert_eq!(ask(Some(Duration::from_millis(500))), [2]);
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    /// Un refus de la première demande n'efface pas la réponse de la seconde.
    #[test]
    fn la_seconde_demande_rattrape_un_echec() {
        let (url, _) = serve(|k| {
            std::thread::sleep(Duration::from_millis(600));
            (if k == 0 { "500 Internal Server Error" } else { "200 OK" }.into(), vec![k as u8])
        });
        assert_eq!(send(&url, None, enter(host_of(&url)), Some(Duration::from_millis(200))).unwrap().body, [1]);
    }

    #[test]
    fn le_quota_se_respecte_sans_refus() {
        let (mut h, start) = (Host::new(usize::MAX), Instant::now());
        let mut left = |ms: u64| {
            let now = start + Duration::from_millis(ms);
            (0..100).filter(|_| h.admit(Some((5., 2.)), now).is_ok()).count()
        };
        assert_eq!([left(0), left(400), left(1100), left(60_000)], [5, 0, 2, 5]);
        h.refuse(start, start + Duration::from_secs(60), None);
        assert_eq!(h.stock, 0.);
    }

    #[test]
    fn un_fichier_abime_est_retelecharge() {
        let key = format!("essai {}", std::process::id());
        let load = |v: &'static [u8]| cached(&key, &|_| true, || Ok(v.to_vec())).unwrap();
        assert_eq!(load(b"bon contenu"), b"bon contenu");
        assert_eq!(load(b"autre"), b"bon contenu");
        let mut file = std::fs::read(place(&key)).unwrap();
        file[18] ^= 1;
        std::fs::write(place(&key), &file).unwrap();
        assert_eq!(load(b"nouveau"), b"nouveau");
        std::fs::write(place(&key), &file[..9]).unwrap();
        assert_eq!(load(b"court"), b"court");
        // Cache de l'ancienne version : repris une fois, puis rangé au nouveau format.
        std::fs::remove_file(place(&key)).unwrap();
        std::fs::write(legacy(&key), b"ancien").unwrap();
        assert_eq!(load(b"non"), b"ancien");
        assert!(!legacy(&key).exists());
        std::fs::remove_file(place(&key)).unwrap();
    }

    #[test]
    fn deux_demandes_n_en_font_qu_une() {
        let (key, count) = (format!("vol {}", std::process::id()), AtomicUsize::new(0));
        let load = || {
            count.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Ok(b"x".to_vec())
        };
        std::thread::scope(|s| (0..8).for_each(|_| drop(s.spawn(|| cached(&key, &|_| true, load).unwrap()))));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        std::fs::remove_file(place(&key)).unwrap();
    }

    #[test]
    fn le_rythme_baisse_une_fois_par_vague_et_remonte() {
        let mut h = Host::new(8);
        let start = Instant::now();
        let later = start + Duration::from_millis(100);
        (0..8).for_each(|_| h.refuse(start, later, None));
        assert_eq!((h.limit, h.refusals), (4, 1));
        h.refuse(start, later, Some(Duration::from_secs(9)));
        assert!(h.next >= later + Duration::from_secs(9));
        (0..200).for_each(|_| h.accept());
        assert!(h.limit == 8 && h.gap == Duration::ZERO);
    }

    #[test]
    fn une_adresse_s_ecrit_dans_une_url() {
        assert_eq!(escape("10 rue de l'Église"), "10%20rue%20de%20l%27%C3%89glise");
    }
}
