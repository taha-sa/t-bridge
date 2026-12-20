//! Düğüm: bağlantı yaşam döngüsü, eşleştirme, mesaj yönlendirme ve dosya aktarımı.
use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinSet,
    time::{sleep, timeout},
};

use crate::{
    discovery::{self, Advertiser, Browser},
    files,
    host::Host,
    proto::{self, Datagram, Msg, PROTO_VERSION},
    store::{Identity, OutItem, Store, load_json, save_json},
    tls,
    types::*,
};

const CHUNK: usize = 256 * 1024;
/// Disk okuma/yazma tamponu (Android MediaStore/FUSE ve Windows'ta syscall sayısını azaltır).
const IO_BUF: usize = 2 * 1024 * 1024;
/// Ağ ile disk boru hattı arasında uçuşta tutulabilecek en çok blok sayısı (16 × 256 KB = 4 MB).
const PIPE_DEPTH: usize = 16;
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
const PAIR_CODE_TTL: Duration = Duration::from_secs(300);
/// Bir kod bu kadar yanlış denemeden sonra geçersiz kılınır (PC yeni kod gösterir).
const PAIR_MAX_WRONG: u32 = 3;
const PAIR_BACKOFF_BASE: Duration = Duration::from_secs(30);
const PAIR_BACKOFF_CAP: Duration = Duration::from_secs(600);
/// mDNS tarama penceresi: tetiklenince bu süre açık kalır, sonra daemon kapanır (pil).
const SCAN_WINDOW: Duration = Duration::from_secs(25);
/// Sessiz yeniden deneme başarısızlıkları art arda bu sayıya ulaşınca kısa mDNS taraması açılır.
const AUTO_RESCAN_AFTER_FAILS: u32 = 3;
const AUTO_RESCAN_WINDOW: Duration = Duration::from_secs(10);
/// Sunucu: yerel IPv4 değişikliklerini denetleme aralığı.
const IFACE_WATCH_INTERVAL: Duration = Duration::from_secs(5);
/// Sessiz doğrudan denemeler (tarama/mDNS yok, arayüz durumu değişmez): artan aralık, üst sınır 30 sn.
const SILENT_FIRST: Duration = Duration::from_secs(1);
const SILENT_MAX: Duration = Duration::from_secs(30);
/// Tek adres için el sıkışma zaman aşımı.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Adresler yarışır; her sonraki adres bu kadar geç başlar (aynı bilgisayarın iki adresinin
/// birden kazanıp birbirinin oturumunu düşürmesini önler, ölü adres ise yalnızca bu kadar geciktirir).
const CONNECT_STAGGER: Duration = Duration::from_millis(200);
const MAX_PARALLEL_ADDRS: usize = 6;

const RUN: u8 = 0;
const PAUSE: u8 = 1;
const CANCEL: u8 = 2;

/// Akış sıfırlama kodları.
const RESET_PAUSE: u32 = 1;
const RESET_CANCEL: u32 = 2;

pub(crate) fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) struct Session {
    pub peer: PeerInfo,
    pub conn: Connection,
    tx: mpsc::UnboundedSender<Msg>,
    /// Eşin duyurduğu yetenekler (eski eş: boş).
    pub caps: Vec<String>,
}

impl Session {
    pub fn has_cap(&self, cap: &str) -> bool {
        self.caps.iter().any(|c| c == cap)
    }

    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
    }
}

/// Ekran paylaşımı çıkışı: kareler kanaldan tek yönlü akışa sırayla yazılır.
pub(crate) struct ScreenOut {
    tx: mpsc::UnboundedSender<(crate::screen::FrameHeader, Vec<u8>)>,
    gate: Arc<Mutex<crate::screen::Gate>>,
}

/// Yazıcı alıcısı kapandıysa yuvayı boşaltır; true = az önce zehirliydi.
fn reset_if_dead(slot: &mut Option<ScreenOut>) -> bool {
    if slot.as_ref().is_some_and(|o| o.tx.is_closed()) {
        *slot = None;
        return true;
    }
    false
}

#[cfg(test)]
mod video_slot_tests {
    use super::*;
    use crate::screen::{Gate, Offer};

    #[test]
    fn dead_writer_slot_is_reset_and_key_requested() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut slot = Some(ScreenOut { tx, gate: Arc::new(Mutex::new(Gate::new())) });
        assert!(!reset_if_dead(&mut slot)); // canlı
        drop(rx); // yazıcı görevi öldü
        assert!(reset_if_dead(&mut slot));
        assert!(slot.is_none());
        let mut g = Gate::awaiting_key(false);
        assert_eq!(g.offer(0, false, 1), Offer::Drop); // P kare atılır
        assert!(g.take_want_key()); // anahtar kare istenir
        assert_eq!(g.offer(1, true, 1), Offer::Accept);
    }
}

/// Alıcı tarafında kalıcı küçük durum: tamamlanmış ve iptal edilmiş aktarım anahtarları.
#[derive(Default, Serialize, Deserialize)]
struct IncPersist {
    completed: Vec<(String, String)>,
    cancelled: Vec<String>,
}

struct IncOpen {
    file: std::fs::File,
    key: String,
    name: String,
    size: u64,
    offset: u64,
}

enum Accept {
    Offset(u64),
    Cancelled,
    AlreadyDone(Option<String>),
    Failed(Option<String>),
}

/// Akış karşı tarafça durduruldu/sıfırlandı: kalıcı hata değil, kuyrukta kalır.
#[derive(Debug, thiserror::Error)]
#[error("akış kesildi: {0}")]
struct Interrupted(String);

fn intr<E: std::fmt::Display>(e: E) -> anyhow::Error {
    Interrupted(e.to_string()).into()
}

type ResultTx = oneshot::Sender<(bool, Option<String>)>;

pub(crate) struct Inner {
    pub cfg: NodeConfig,
    host: Arc<dyn Host>,
    store: Store,
    ident: Identity,
    fp: String,
    rt: tokio::runtime::Handle,
    peers: Mutex<Vec<PeerInfo>>,
    session: Mutex<Option<Arc<Session>>>,
    state: Mutex<ConnState>,
    pair_code: Mutex<Option<(String, Instant)>>,
    pair_guard: Mutex<PairGuard>,
    pending_pair: Mutex<Option<(ServerInfo, String)>>,
    discovered: Mutex<Vec<ServerInfo>>,
    browser: Mutex<Option<Browser>>,
    advertiser: Mutex<Option<Advertiser>>,
    endpoint: Mutex<Option<Endpoint>>,
    nudge: Notify,
    /// Tarama penceresi sayacı: her başlatma/durdurma artar, eski zamanlayıcılar etkisiz kalır.
    scan_gen: AtomicU64,
    scanning: AtomicBool,
    scan_window: Mutex<Duration>,
    /// Bir sonraki bağlanma denemesi tetiklenmiş (görünür): `Connecting` yalnızca o zaman gösterilir.
    loud: AtomicBool,
    last_clip: Mutex<Option<blake3::Hash>>,
    // Aktarımlar
    queue: Mutex<Vec<OutItem>>,
    out_notify: Notify,
    active_out: Mutex<Option<(u64, Arc<AtomicU8>)>>,
    pending_accept: Mutex<HashMap<u64, oneshot::Sender<Accept>>>,
    pending_result: Mutex<HashMap<u64, ResultTx>>,
    inc_open: Mutex<HashMap<u64, IncOpen>>,
    /// PC: etkin ekran paylaşımı çıkışı (video akışı yazıcısı + geri basınç kapısı).
    screen_out: Mutex<Option<ScreenOut>>,
    /// Telefon: etkin kamera video akışı çıkışı.
    cam_out: Mutex<Option<ScreenOut>>,
    /// Telefon: PC ile saat farkı kestirimi (ping/pong), PC: telefonun son alıcı istatistikleri.
    clock: Mutex<crate::screen::ClockSync>,
    sync_on: AtomicBool,
    sync_seq: AtomicU64,
    phone_stats: Mutex<Option<(Instant, ScreenStatsReport)>>,
    active_in: Mutex<HashMap<u64, Arc<AtomicU8>>>,
    inc_persist: Mutex<IncPersist>,
    transfers: Mutex<BTreeMap<(u8, u64), TransferInfo>>,
    port: Mutex<u16>,
    stopped: AtomicBool,
}

fn dir_key(d: Direction) -> u8 {
    match d {
        Direction::Outgoing => 0,
        Direction::Incoming => 1,
    }
}

impl Inner {
    pub fn new(cfg: NodeConfig, host: Arc<dyn Host>, rt: tokio::runtime::Handle) -> Result<Arc<Self>> {
        let store = Store::new(&cfg.data_dir)?;
        let ident = Identity::load_or_create(store.dir())?;
        let fp = ident.fingerprint();
        let peers = store.peers();
        let queue = store.queue();
        let inc_persist: IncPersist = load_json(&store.dir().join("incoming.json"));
        let mut transfers = BTreeMap::new();
        for it in &queue {
            if it.cancelled {
                continue;
            }
            transfers.insert(
                (0, it.id),
                TransferInfo {
                    id: it.id,
                    direction: Direction::Outgoing,
                    name: it.src.name.clone(),
                    size: it.src.size,
                    done: 0,
                    state: if it.paused { TransferState::Paused } else { TransferState::Queued },
                    speed: 0,
                    detail: None,
                },
            );
        }
        Ok(Arc::new(Self {
            host,
            store,
            ident,
            fp,
            rt,
            peers: Mutex::new(peers),
            session: Mutex::new(None),
            state: Mutex::new(ConnState::Disconnected),
            pair_code: Mutex::new(None),
            pair_guard: Mutex::new(PairGuard::default()),
            pending_pair: Mutex::new(None),
            discovered: Mutex::new(Vec::new()),
            browser: Mutex::new(None),
            advertiser: Mutex::new(None),
            endpoint: Mutex::new(None),
            nudge: Notify::new(),
            scan_gen: AtomicU64::new(0),
            scanning: AtomicBool::new(false),
            scan_window: Mutex::new(SCAN_WINDOW),
            loud: AtomicBool::new(false),
            last_clip: Mutex::new(None),
            queue: Mutex::new(queue),
            out_notify: Notify::new(),
            active_out: Mutex::new(None),
            pending_accept: Mutex::new(HashMap::new()),
            pending_result: Mutex::new(HashMap::new()),
            inc_open: Mutex::new(HashMap::new()),
            screen_out: Mutex::new(None),
            cam_out: Mutex::new(None),
            clock: Mutex::new(Default::default()),
            sync_on: AtomicBool::new(false),
            sync_seq: AtomicU64::new(0),
            phone_stats: Mutex::new(None),
            active_in: Mutex::new(HashMap::new()),
            inc_persist: Mutex::new(inc_persist),
            transfers: Mutex::new(transfers),
            port: Mutex::new(0),
            stopped: AtomicBool::new(false),
            cfg,
        }))
    }

    pub fn device_id(&self) -> &str {
        &self.ident.id
    }

    pub fn fingerprint(&self) -> &str {
        &self.fp
    }

    pub fn port(&self) -> u16 {
        *lk(&self.port)
    }

    fn emit(&self, e: Event) {
        self.host.on_event(e);
    }

    pub fn session(&self) -> Option<Arc<Session>> {
        lk(&self.session).clone()
    }

    pub fn state(&self) -> ConnState {
        *lk(&self.state)
    }

    pub fn current_peer(&self) -> Option<PeerInfo> {
        self.session().map(|s| s.peer.clone())
    }

    fn set_state(&self, st: ConnState) {
        let peer = self.current_peer();
        {
            let mut g = lk(&self.state);
            if *g == st && st != ConnState::Connected {
                return;
            }
            *g = st;
        }
        self.emit(Event::State { state: st, peer });
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        lk(&self.peers).clone()
    }

    fn upsert_peer(&self, p: PeerInfo) {
        let list = {
            let mut g = lk(&self.peers);
            g.retain(|x| x.fingerprint != p.fingerprint);
            g.insert(0, p);
            g.clone()
        };
        if let Err(e) = self.store.save_peers(&list) {
            log::warn!("eşler kaydedilemedi: {e:#}");
        }
    }

    pub fn unpair(&self, id: &str) {
        let list = {
            let mut g = lk(&self.peers);
            g.retain(|x| x.id != id);
            g.clone()
        };
        let _ = self.store.save_peers(&list);
        if let Some(s) = self.session()
            && s.peer.id == id {
                s.conn.close(0u32.into(), b"unpaired");
            }
    }

    fn save_queue(&self) {
        let q = lk(&self.queue).clone();
        if let Err(e) = self.store.save_queue(&q) {
            log::warn!("kuyruk kaydedilemedi: {e:#}");
        }
    }

    fn save_inc(&self) {
        let g = lk(&self.inc_persist);
        let _ = save_json(&self.store.dir().join("incoming.json"), &*g);
    }

    // ---------- Aktarım kaydı (UI) ----------

    pub fn transfers(&self) -> Vec<TransferInfo> {
        lk(&self.transfers).values().cloned().collect()
    }

    fn put_transfer(&self, t: TransferInfo) {
        lk(&self.transfers).insert((dir_key(t.direction), t.id), t.clone());
        self.emit(Event::Transfer { info: t });
    }

    fn patch_transfer(&self, dir: Direction, id: u64, f: impl FnOnce(&mut TransferInfo)) {
        let t = {
            let mut g = lk(&self.transfers);
            let Some(t) = g.get_mut(&(dir_key(dir), id)) else { return };
            f(t);
            t.clone()
        };
        self.emit(Event::Transfer { info: t });
    }

    pub fn clear_finished(&self) {
        let removed: Vec<(u64, Direction)> = {
            let mut g = lk(&self.transfers);
            let ids: Vec<_> = g
                .iter()
                .filter(|(_, t)| matches!(t.state, TransferState::Done | TransferState::Failed | TransferState::Cancelled))
                .map(|(k, t)| (*k, t.direction))
                .collect();
            for (k, _) in &ids {
                g.remove(k);
            }
            ids.into_iter().map(|((_, id), d)| (id, d)).collect()
        };
        for (id, direction) in removed {
            self.emit(Event::TransferRemoved { id, direction });
        }
    }

    // ---------- Başlatma ----------

    pub fn start(self: &Arc<Self>) -> Result<()> {
        match self.cfg.role {
            Role::Server => self.start_server(),
            Role::Client => self.start_client(),
        }
    }

    fn start_server(self: &Arc<Self>) -> Result<()> {
        let sc = tls::server_config(&self.ident)?;
        let _guard = self.rt.enter();
        let ep = match Endpoint::server(sc.clone(), SocketAddr::from(([0, 0, 0, 0], self.cfg.port))) {
            Ok(ep) => ep,
            Err(e) if self.cfg.port != 0 => {
                log::warn!("port {} kullanılamadı ({e}); otomatik port", self.cfg.port);
                Endpoint::server(sc, SocketAddr::from(([0, 0, 0, 0], 0)))?
            }
            Err(e) => return Err(e.into()),
        };
        let port = ep.local_addr()?.port();
        *lk(&self.port) = port;
        *lk(&self.endpoint) = Some(ep.clone());
        self.restart_advertiser();
        let initial_ips = discovery::local_ipv4s();
        let me_watch = self.clone();
        self.rt.spawn(async move {
            let mut last_ips = initial_ips;
            while !me_watch.stopped.load(Ordering::SeqCst) {
                sleep(IFACE_WATCH_INTERVAL).await;
                if me_watch.stopped.load(Ordering::SeqCst) {
                    break;
                }
                let me_ips = me_watch.clone();
                let Ok(cur) = tokio::task::spawn_blocking(discovery::local_ipv4s).await else {
                    continue;
                };
                if cur != last_ips && !me_ips.stopped.load(Ordering::SeqCst) {
                    log::info!("yerel IPv4 listesi değişti ({:?} -> {:?}), mDNS ilanı yenileniyor", last_ips, cur);
                    last_ips = cur;
                    let me_adv = me_ips.clone();
                    let _ = tokio::task::spawn_blocking(move || me_adv.restart_advertiser()).await;
                }
            }
        });
        let me = self.clone();
        self.rt.spawn(async move {
            while let Some(inc) = ep.accept().await {
                let me = me.clone();
                tokio::spawn(async move {
                    if let Err(e) = me.handle_incoming(inc).await {
                        log::info!("gelen bağlantı reddedildi/kapandı: {e:#}");
                    }
                });
            }
        });
        Ok(())
    }

    fn restart_advertiser(&self) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let port = self.port();
        if port == 0 {
            return;
        }
        // Önce eski ilanı kapat ki aynı servis adında çakışma olmasın.
        *lk(&self.advertiser) = None;
        match Advertiser::start(&self.ident.id, &self.cfg.device_name, &self.fp, port) {
            Ok(a) => *lk(&self.advertiser) = Some(a),
            Err(e) => log::warn!("mDNS ilanı başlatılamadı: {e:#}"),
        }
    }

    async fn handle_incoming(self: Arc<Self>, inc: quinn::Incoming) -> Result<()> {
        let conn = timeout(Duration::from_secs(10), inc).await.context("el sıkışma zaman aşımı")??;
        let fp = tls::peer_fingerprint(&conn).ok_or_else(|| anyhow!("istemci sertifikası yok"))?;
        let (mut send, mut recv) = timeout(Duration::from_secs(10), conn.accept_bi()).await.context("hello zaman aşımı")??;
        let hello = timeout(Duration::from_secs(10), proto::read_msg(&mut recv)).await??;
        let Some(Msg::Hello { version, id, name, platform, pair_code, caps: peer_caps }) = hello else {
            bail!("beklenmeyen ilk mesaj");
        };
        let reject = |reason: &str| -> Result<Vec<u8>> { proto::encode(&Msg::Reject { reason: reason.into() }) };
        if version != PROTO_VERSION {
            send.write_all(&reject("sürüm uyumsuz")?).await?;
            let _ = send.finish();
            tokio::time::sleep(Duration::from_millis(200)).await;
            bail!("sürüm uyumsuz: {version}");
        }
        let known = lk(&self.peers).iter().any(|p| p.fingerprint == fp);
        let mut paired_now = false;
        if !known {
            let ip = conn.remote_address().ip();
            let (ok, why, rotated) = self.check_pair_attempt(ip, pair_code.as_deref(), Instant::now());
            if rotated {
                self.emit(Event::PairCodeRotated);
            }
            if !ok {
                send.write_all(&reject(&why)?).await?;
                let _ = send.finish();
                tokio::time::sleep(Duration::from_millis(200)).await;
                conn.close(1u32.into(), b"rejected");
                bail!("{why}");
            }
            paired_now = true;
        }
        let safe_id = sanitize_peer_id(&id, &fp);
        let peer = PeerInfo { id: safe_id, name, platform, fingerprint: fp, addrs: vec![conn.remote_address().to_string()] };
        self.upsert_peer(peer.clone());
        send.write_all(&proto::encode(&Msg::Welcome {
            id: self.ident.id.clone(),
            name: self.cfg.device_name.clone(),
            platform: self.cfg.platform,
            caps: proto::local_caps(),
        })?)
        .await?;
        if paired_now {
            self.emit(Event::Paired { peer: peer.clone() });
        }
        self.start_session(peer, conn, send, recv, peer_caps);
        Ok(())
    }

    /// Eşleştirme denemesini denetler: (kabul, ret nedeni, kod yenilendi mi). Sayaçlar tek kilit altında tutulur
    /// (eşzamanlı el sıkışmalar sayaçtan kaçamaz).
    fn check_pair_attempt(&self, ip: std::net::IpAddr, given: Option<&str>, now: Instant) -> (bool, String, bool) {
        let mut guard = lk(&self.pair_guard);
        if let Some(left) = guard.locked_for(ip, now) {
            log::warn!("eşleştirme: {ip} bekleme süresinde ({}s kaldı), deneme yok sayıldı", left.as_secs());
            return (false, format!("çok fazla hatalı deneme, {} sn sonra tekrar deneyin", left.as_secs().max(1)), false);
        }
        let Some(given) = given else {
            return (false, "eşleşmemiş cihaz".into(), false);
        };
        let mut code = lk(&self.pair_code);
        let matched = match &*code {
            Some((c, exp)) => {
                let eq = constant_eq(c, given);
                now < *exp && eq
            }
            None => false,
        };
        if matched {
            // Tek kullanımlık: kilidi bırakmadan tüket (eşzamanlı ikinci el sıkışma aynı kodu kullanamaz).
            *code = None;
            guard.on_success(ip);
            log::info!("eşleştirme: {ip} doğru kod ile eşleşti");
            return (true, String::new(), false);
        }
        let backoff = guard.on_failure(ip, now);
        guard.wrong += 1;
        log::warn!("eşleştirme: {ip} yanlış/süresi dolmuş kod (kod için {}. hata, bu IP için {}. hata)", guard.wrong, guard.strikes(ip));
        let mut rotated = false;
        if guard.wrong >= PAIR_MAX_WRONG && code.is_some() {
            // Kodu geçersiz kıl ve yenisini üret: arayüz PairCodeRotated ile yeniden okur.
            *code = Some((format!("{:06}", rand::random_range(0..1_000_000u32)), now + PAIR_CODE_TTL));
            guard.wrong = 0;
            rotated = true;
            log::warn!("eşleştirme: {PAIR_MAX_WRONG} yanlış deneme, kod yenilendi");
        }
        let why = match backoff {
            Some(d) => format!("eşleştirme kodu hatalı; {} sn beklemeniz gerekiyor", d.as_secs()),
            None => "eşleştirme kodu hatalı veya süresi dolmuş".to_string(),
        };
        (false, why, rotated)
    }

    fn start_client(self: &Arc<Self>) -> Result<()> {
        let _guard = self.rt.enter();
        let ep = Endpoint::client(SocketAddr::from(([0, 0, 0, 0], 0)))?;
        *lk(&self.endpoint) = Some(ep.clone());
        let me = self.clone();
        self.rt.spawn(async move { me.client_loop(ep).await });
        Ok(())
    }

    fn set_browsing(self: &Arc<Self>, on: bool) {
        let mut g = lk(&self.browser);
        if on && g.is_none() {
            let weak: Weak<Inner> = Arc::downgrade(self);
            match Browser::start(move |list| {
                if let Some(me) = weak.upgrade() {
                    me.on_discovered(list);
                }
            }) {
                Ok(b) => *g = Some(b),
                Err(e) => log::warn!("mDNS arama başlatılamadı: {e:#}"),
            }
        } else if !on {
            *g = None;
        }
    }

    fn on_discovered(&self, mut list: Vec<ServerInfo>) {
        let peers = self.peers();
        for s in &mut list {
            s.paired = peers.iter().any(|p| p.fingerprint == s.fingerprint);
        }
        list.sort_by(|a, b| b.paired.cmp(&a.paired).then(a.name.cmp(&b.name)));
        *lk(&self.discovered) = list.clone();
        if !list.is_empty() {
            self.loud.store(true, Ordering::Relaxed);
        }
        self.emit(Event::Discovered { servers: list });
        self.nudge.notify_one();
    }

    pub fn discovered(&self) -> Vec<ServerInfo> {
        lk(&self.discovered).clone()
    }

    /// Sınırlı bir mDNS tarama penceresi açar (uygulama öne geldi, Wi-Fi geldi, bağlantı koptu,
    /// kullanıcı istedi, eşleştirme kartı açıldı). Pencere bitince tarayıcı kapanır; durum sabit kalır.
    /// Bağlıyken yalnızca dürter. Ayrıca hemen (tarama beklemeden) bilinen adreslere görünür deneme yapılır.
    pub fn rescan(self: &Arc<Self>) {
        let window = *lk(&self.scan_window);
        self.rescan_with_window(window, false);
    }

    fn rescan_with_window(self: &Arc<Self>, window: Duration, force: bool) {
        if self.cfg.role != Role::Client || (!force && self.session().is_some()) {
            self.nudge.notify_one();
            return;
        }
        self.loud.store(true, Ordering::Relaxed);
        let gn = self.scan_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let me = self.clone();
        self.rt.spawn_blocking(move || {
            // Bu arada yeni bir tarama/durdurma geldiyse ya da bağlandıysa vazgeç.
            if me.scan_gen.load(Ordering::SeqCst) != gn || (!force && me.session().is_some()) {
                return;
            }
            *lk(&me.browser) = None;
            *lk(&me.discovered) = Vec::new();
            me.emit(Event::Discovered { servers: Vec::new() });
            me.set_browsing(true);
            if !me.scanning.swap(true, Ordering::SeqCst) {
                me.emit(Event::Scanning { on: true });
            }
            me.nudge.notify_one();
            let me2 = me.clone();
            me.rt.spawn(async move {
                sleep(window).await;
                if me2.scan_gen.load(Ordering::SeqCst) == gn {
                    me2.stop_scan();
                }
            });
        });
    }

    /// Ağ değişti veya kullanıcı elle yenileme istedi:
    /// - Sunucu: mDNS ilanını mevcut port ve arayüzlerle yeniden kaydet.
    /// - İstemci: QUIC UDP soketini yeni `0.0.0.0:0` soketine bağla, bayat oturumu kapat,
    ///   bekleme süresini sıfırla ve taze mDNS taraması başlat.
    pub fn refresh_network(self: &Arc<Self>) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        match self.cfg.role {
            Role::Server => {
                let me = self.clone();
                self.rt.spawn_blocking(move || {
                    me.restart_advertiser();
                });
            }
            Role::Client => {
                let _guard = self.rt.enter();
                if let Some(ep) = lk(&self.endpoint).clone() {
                    match std::net::UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0))) {
                        Ok(sock) => {
                            if let Err(e) = ep.rebind(sock) {
                                log::warn!("UDP soketi yeniden bağlanamadı: {e:#}");
                            }
                        }
                        Err(e) => log::warn!("yeni UDP soketi açılamadı: {e:#}"),
                    }
                }
                if let Some(s) = self.session() {
                    s.conn.close(0u32.into(), b"network_refresh");
                }
                self.loud.store(true, Ordering::Relaxed);
                let window = *lk(&self.scan_window);
                self.rescan_with_window(window, true);
                self.nudge.notify_one();
            }
        }
    }

    /// Taramayı hemen kapatır (pencere bitti ya da bağlandı) ve bekleyen zamanlayıcıları geçersiz kılar.
    fn stop_scan(&self) {
        self.scan_gen.fetch_add(1, Ordering::SeqCst);
        *lk(&self.browser) = None;
        if self.scanning.swap(false, Ordering::SeqCst) {
            self.emit(Event::Scanning { on: false });
        }
    }

    /// Tarama penceresi açık mı (yalnızca istemci).
    pub fn is_scanning(&self) -> bool {
        self.scanning.load(Ordering::SeqCst)
    }

    /// Test/ayar: tarama penceresi süresi.
    pub fn set_scan_window(&self, d: Duration) {
        *lk(&self.scan_window) = d;
    }

    /// Eşleşmiş bilgisayar için denenecek adresler: son başarılı adres önce, sonra mDNS'ten gelenler,
    /// sonra kayıtlı diğerleri.
    fn candidate_addrs(&self, p: &PeerInfo) -> Vec<String> {
        let mut addrs: Vec<String> = Vec::new();
        let mut push = |a: &String| {
            if !addrs.contains(a) {
                addrs.push(a.clone());
            }
        };
        if let Some(a) = p.addrs.first() {
            push(a);
        }
        for s in self.discovered().iter().filter(|s| s.fingerprint == p.fingerprint) {
            s.addrs.iter().for_each(&mut push);
        }
        p.addrs.iter().for_each(&mut push);
        addrs
    }

    async fn client_loop(self: Arc<Self>, ep: Endpoint) {
        let mut backoff = SILENT_FIRST;
        let mut fail_streak: u32 = 0;
        while !self.stopped.load(Ordering::SeqCst) {
            // Bekleyen eşleştirme isteği öncelikli (kullanıcı tetikledi: görünür).
            let pending = lk(&self.pending_pair).take();
            if let Some((srv, code)) = pending {
                self.set_state(ConnState::Connecting);
                match self.connect(&ep, &srv.addrs, &srv.fingerprint, Some(code)).await {
                    Ok((peer, conn, send, recv, caps)) => {
                        self.upsert_peer(peer.clone());
                        self.emit(Event::Paired { peer: peer.clone() });
                        self.run_client_session(peer, conn, send, recv, caps).await;
                        backoff = SILENT_FIRST;
                        fail_streak = 0;
                        continue;
                    }
                    Err(e) => {
                        self.emit(Event::PairFailed { reason: format!("{e:#}") });
                        self.set_state(ConnState::Disconnected);
                    }
                }
            }
            let peers: Vec<PeerInfo> = self.peers().into_iter().filter(|p| p.platform == Platform::Desktop).collect();
            if peers.is_empty() {
                // Eşleşmiş bilgisayar yok: denenecek bir şey yok, yalnızca tetikleyici bekle.
                self.nudge.notified().await;
                backoff = SILENT_FIRST;
                fail_streak = 0;
                continue;
            }
            // Bu turdan önce birikmiş dürtmeyi tüket; tur sırasında gelenler bir sonraki turu hemen başlatır.
            let _ = timeout(Duration::ZERO, self.nudge.notified()).await;
            // Görünür (tetiklenmiş) deneme `Connecting` gösterir; zamanlayıcıyla gelen sessiz deneme göstermez.
            let loud = self.loud.swap(false, Ordering::Relaxed);
            if loud {
                self.set_state(ConnState::Connecting);
            }
            let mut connected = false;
            for p in &peers {
                let addrs = self.candidate_addrs(p);
                if addrs.is_empty() {
                    continue;
                }
                match self.connect(&ep, &addrs, &p.fingerprint, None).await {
                    Ok((peer, conn, send, recv, caps)) => {
                        self.upsert_peer(peer.clone());
                        self.run_client_session(peer, conn, send, recv, caps).await;
                        connected = true;
                        break;
                    }
                    Err(e) => log::info!("{} bağlanamadı: {e:#}", p.name),
                }
            }
            if connected {
                backoff = SILENT_FIRST;
                fail_streak = 0;
                // Oturum bitişinde bırakılan dürtmeyi tüket (aynı kopuş için ikinci deneme olmasın).
                let _ = timeout(Duration::ZERO, self.nudge.notified()).await;
                continue;
            }
            fail_streak = fail_streak.saturating_add(1);
            if fail_streak >= AUTO_RESCAN_AFTER_FAILS && !self.is_scanning() {
                fail_streak = 0;
                log::info!("{AUTO_RESCAN_AFTER_FAILS} ardışık başarısız deneme; kısa mDNS yenileme başlatılıyor");
                self.rescan_with_window(AUTO_RESCAN_WINDOW, false);
            }
            if loud {
                self.set_state(ConnState::Disconnected);
            }
            // Bekle: dürtme (tetikleyici, mDNS buldu) gelirse aralık sıfırlanır; gelmezse artar.
            if timeout(backoff, self.nudge.notified()).await.is_ok() {
                backoff = SILENT_FIRST;
            } else {
                backoff = (backoff * 2).min(SILENT_MAX);
            }
        }
    }

    async fn run_client_session(self: &Arc<Self>, peer: PeerInfo, conn: Connection, send: SendStream, recv: RecvStream, caps: Vec<String>) {
        self.stop_scan();
        let s = self.start_session(peer, conn, send, recv, caps);
        s.conn.closed().await;
        // Kısa bekleme: temizlik görevinin durumu güncellemesi için.
        sleep(Duration::from_millis(100)).await;
    }

    /// Adresleri yarıştırır (kademeli başlatma): ilk başaran kazanır, kalanlar iptal edilir.
    async fn connect(
        &self,
        ep: &Endpoint,
        addrs: &[String],
        server_fp: &str,
        pair_code: Option<String>,
    ) -> Result<(PeerInfo, Connection, SendStream, RecvStream, Vec<String>)> {
        let cc = tls::client_config(&self.ident, server_fp)?;
        let hello = proto::encode(&Msg::Hello {
            version: PROTO_VERSION,
            id: self.ident.id.clone(),
            name: self.cfg.device_name.clone(),
            platform: self.cfg.platform,
            pair_code,
            caps: proto::local_caps(),
        })?;
        let mut set = JoinSet::new();
        let mut seen: Vec<SocketAddr> = Vec::new();
        for a in addrs {
            let Ok(addr) = a.parse::<SocketAddr>() else { continue };
            if seen.contains(&addr) || seen.len() >= MAX_PARALLEL_ADDRS {
                continue;
            }
            let delay = CONNECT_STAGGER * seen.len() as u32;
            seen.push(addr);
            let (ep, cc, hello, a) = (ep.clone(), cc.clone(), hello.clone(), a.clone());
            set.spawn(async move {
                sleep(delay).await;
                dial(ep, cc, addr, hello).await.map(|r| (a, r))
            });
        }
        let mut last_err = anyhow!("adres yok");
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok((a, Ok((conn, send, recv, id, name, platform, caps))))) => {
                    set.abort_all();
                    let mut addrs = vec![a];
                    if let Some(old) = lk(&self.peers).iter().find(|p| p.fingerprint == server_fp) {
                        for x in &old.addrs {
                            if !addrs.contains(x) && addrs.len() < 4 {
                                addrs.push(x.clone());
                            }
                        }
                    }
                    let peer = PeerInfo { id, name, platform, fingerprint: server_fp.to_string(), addrs };
                    return Ok((peer, conn, send, recv, caps));
                }
                Ok(Ok((_, Err(reason)))) => {
                    set.abort_all();
                    bail!("reddedildi: {reason}");
                }
                Ok(Err(e)) => last_err = e,
                Err(_) => {}
            }
        }
        Err(last_err)
    }

    // ---------- Oturum ----------

    fn start_session(self: &Arc<Self>, peer: PeerInfo, conn: Connection, mut send: SendStream, mut recv: RecvStream, caps: Vec<String>) -> Arc<Session> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
        let s = Arc::new(Session { peer, conn: conn.clone(), tx, caps });
        if let Some(old) = lk(&self.session).replace(s.clone()) {
            old.conn.close(0u32.into(), b"replaced");
        }
        self.set_state(ConnState::Connected);
        log::info!("bağlandı: {} ({})", s.peer.name, conn.remote_address());

        // Yazıcı: kontrol akışına sıralı yazım.
        let c = conn.clone();
        self.rt.spawn(async move {
            while let Some(m) = rx.recv().await {
                let Ok(b) = proto::encode(&m) else { continue };
                if send.write_all(&b).await.is_err() {
                    c.close(2u32.into(), b"write");
                    break;
                }
            }
        });
        // Okuyucu.
        let me = self.clone();
        let s2 = s.clone();
        self.rt.spawn(async move {
            loop {
                match proto::read_msg(&mut recv).await {
                    Ok(Some(m)) => me.dispatch(&s2, m).await,
                    Ok(None) => break,
                    Err(e) => {
                        log::info!("kontrol akışı kapandı: {e:#}");
                        break;
                    }
                }
            }
            s2.conn.close(0u32.into(), b"eof");
        });
        // Datagramlar (fare).
        let me = self.clone();
        let c = conn.clone();
        self.rt.spawn(async move {
            while let Ok(b) = c.read_datagram().await {
                match proto::decode_datagram(&b) {
                    Some(Datagram::Move { dx, dy }) => me.emit(Event::PointerMove { dx: dx as i32, dy: dy as i32 }),
                    Some(Datagram::Abs { x, y, monitor }) => {
                        me.emit(Event::Screen { cmd: ScreenCmd::Pointer { x, y, monitor: monitor as u32 } })
                    }
                    None => {}
                }
            }
        });
        // Gelen dosya akışları.
        let me = self.clone();
        let s3 = s.clone();
        self.rt.spawn(async move {
            while let Ok(r) = s3.conn.accept_uni().await {
                let me = me.clone();
                let s4 = s3.clone();
                tokio::spawn(async move {
                    if let Err(e) = me.receive_stream(&s4, r).await {
                        log::info!("gelen akış: {e:#}");
                    }
                });
            }
        });
        // Giden kuyruk işçisi.
        let me = self.clone();
        let s5 = s.clone();
        self.rt.spawn(async move { me.out_worker(s5).await });
        // Temizlik.
        let me = self.clone();
        let s6 = s.clone();
        self.rt.spawn(async move {
            let reason = s6.conn.closed().await;
            log::info!("bağlantı kapandı: {reason}");
            me.on_session_closed(&s6);
        });
        s
    }

    fn on_session_closed(self: &Arc<Self>, s: &Arc<Session>) {
        let is_current = {
            let mut g = lk(&self.session);
            if g.as_ref().is_some_and(|c| Arc::ptr_eq(c, s)) {
                *g = None;
                true
            } else {
                false
            }
        };
        // Yerine yeni oturum geçtiyse (hızlı yeniden bağlanma) ortak tablolar yeni oturumundur: dokunma.
        if !is_current {
            return;
        }
        lk(&self.pending_accept).clear();
        lk(&self.pending_result).clear();
        lk(&self.inc_open).clear();
        *lk(&self.screen_out) = None;
        *lk(&self.cam_out) = None;
        *lk(&self.last_clip) = None;
        // Yarım kalan aktarımlar "sırada" görünür; bağlanınca devam eder.
        let ids: Vec<(Direction, u64)> = lk(&self.transfers)
            .values()
            .filter(|t| t.state == TransferState::Active)
            .map(|t| (t.direction, t.id))
            .collect();
        for (d, id) in ids {
            self.patch_transfer(d, id, |t| {
                t.state = TransferState::Queued;
                t.speed = 0;
            });
        }
        self.set_state(ConnState::Disconnected);
        if !self.stopped.load(Ordering::SeqCst) {
            // İstemci: bağlantı koptu -> sınırlı tarama penceresi + hemen deneme. Sunucu: yalnızca dürtme.
            self.rescan();
            self.nudge.notify_one();
        }
    }

    async fn dispatch(self: &Arc<Self>, s: &Arc<Session>, m: Msg) {
        match m {
            Msg::Clip { text } => {
                *lk(&self.last_clip) = Some(clip_hash(&text));
                self.emit(Event::ClipboardReceived { text });
            }
            Msg::Battery { level, charging } => self.emit(Event::Battery { level, charging }),
            Msg::Notif(data) => self.emit(Event::Notification { data }),
            Msg::NotifRemoved { key } => self.emit(Event::NotificationRemoved { key }),
            Msg::NotifExt { key, can_reply, choices } => self.emit(Event::NotificationExt { key, can_reply, choices }),
            Msg::NotifReply { key, text } => self.emit(Event::NotificationReply { key, text }),
            Msg::NotifReplyResult { key, ok, error } => self.emit(Event::NotificationReplyResult { key, ok, error }),
            Msg::ScreenStart { monitor, max_w, max_h, fps, bitrate_kbps } => {
                self.emit(Event::Screen { cmd: ScreenCmd::Start { monitor, max_w, max_h, fps, bitrate_kbps } })
            }
            Msg::ScreenStop => self.emit(Event::Screen { cmd: ScreenCmd::Stop }),
            Msg::ScreenKeyframe => self.emit(Event::Screen { cmd: ScreenCmd::Keyframe }),
            Msg::ScreenConfig { max_w, max_h, fps, bitrate_kbps } => {
                self.emit(Event::Screen { cmd: ScreenCmd::Config { max_w, max_h, fps, bitrate_kbps } })
            }
            Msg::ScreenPointer { x, y, monitor } => self.emit(Event::Screen { cmd: ScreenCmd::Pointer { x, y, monitor } }),
            Msg::ScreenInfo { monitors, current, active, error } => self.emit(Event::ScreenInfo { monitors, current, active, error }),
            Msg::CamStart { w, h, fps, bitrate_kbps } => self.emit(Event::Cam { cmd: CamCmd::Start { w, h, fps, bitrate_kbps } }),
            Msg::CamStop => self.emit(Event::Cam { cmd: CamCmd::Stop }),
            Msg::CamKeyframe => self.emit(Event::Cam { cmd: CamCmd::Keyframe }),
            Msg::CamState { active, w, h, fps, facing, mirror, rotation } => self.emit(Event::CamState { active, w, h, fps, facing, mirror, rotation }),
            Msg::SuiteApps { apps } => self.emit(Event::SuiteApps { apps }),
            Msg::SuiteEvent { app, name, json } => self.emit(Event::SuiteEvent { app, name, json }),
            Msg::SuiteCmd { req, app, name, json } => self.emit(Event::SuiteCmd { req, app, name, json }),
            Msg::SuiteReply { req, ok, json, error } => self.emit(Event::SuiteReply { req, ok, json, error }),
            Msg::ScreenNotice { secure } => self.emit(Event::ScreenNotice { secure }),
            Msg::ScreenAck { pts_us } => {
                if let Some(o) = lk(&self.screen_out).as_ref() {
                    lk(&o.gate).ack(pts_us);
                }
            }
            Msg::ScreenStats(r) => *lk(&self.phone_stats) = Some((Instant::now(), r)),
            Msg::ScreenPing { seq, t0_us } => {
                s.send(Msg::ScreenPong { seq, t0_us, t1_us: crate::screen::now_us() });
            }
            Msg::ScreenPong { t0_us, t1_us, .. } => {
                lk(&self.clock).sample(t0_us, t1_us, crate::screen::now_us());
            }
            Msg::AppIcon { package, png } => self.emit(Event::AppIcon { package, png }),
            Msg::NowPlaying(info) => self.emit(Event::NowPlaying { info }),
            Msg::Pc(cmd) => self.emit(Event::Pc { cmd }),
            Msg::KeyDown { key } => self.emit(Event::Key { key, down: true }),
            Msg::KeyUp { key } => self.emit(Event::Key { key, down: false }),
            Msg::Phone(cmd) => self.emit(Event::Phone { cmd }),
            Msg::FileOffer { id, name, size } => {
                if let Err(e) = self.on_offer(s, id, name, size).await {
                    log::warn!("teklif işlenemedi: {e:#}");
                    s.send(Msg::FileResult { id, ok: false, detail: Some(format!("{e:#}")) });
                }
            }
            Msg::FileAccept { id, offset } => {
                if let Some(tx) = lk(&self.pending_accept).remove(&id) {
                    let _ = tx.send(Accept::Offset(offset));
                }
            }
            Msg::FileResult { id, ok, detail } => {
                if let Some(tx) = lk(&self.pending_accept).remove(&id) {
                    // Teklife doğrudan sonuçla yanıt: zaten alınmış (ok) veya hedef açılamadı.
                    let _ = tx.send(if ok { Accept::AlreadyDone(detail) } else { Accept::Failed(detail) });
                } else if let Some(tx) = lk(&self.pending_result).remove(&id) {
                    let _ = tx.send((ok, detail));
                }
            }
            Msg::FilePause { id } => {
                if self.is_outgoing(id) {
                    self.pause_out(id, false);
                } else {
                    self.patch_transfer(Direction::Incoming, id, |t| {
                        t.state = TransferState::Paused;
                        t.speed = 0;
                    });
                }
            }
            Msg::FileResume { id } => {
                if self.is_outgoing(id) {
                    self.resume_out(id);
                }
            }
            Msg::FileCancel { id } => {
                if self.is_outgoing(id) {
                    self.cancel_out(id, false);
                } else {
                    self.cancel_in_local(s, id);
                }
            }
            Msg::Hello { .. } | Msg::Welcome { .. } | Msg::Reject { .. } => {}
        }
    }

    // ---------- Pano ----------

    pub fn send_clipboard(&self, text: String) -> bool {
        self.send_clipboard_inner(text, false)
    }

    pub fn send_clipboard_force(&self, text: String) -> bool {
        self.send_clipboard_inner(text, true)
    }

    fn send_clipboard_inner(&self, text: String, force: bool) -> bool {
        if text.is_empty() || text.len() > proto::MAX_CLIP {
            return false;
        }
        // Bağlı değilken kaydetme: bağlandıktan sonra aynı metin yeniden kopyalanınca gidebilsin.
        let Some(s) = self.session() else { return false };
        let h = clip_hash(&text);
        {
            let mut g = lk(&self.last_clip);
            if !force && *g == Some(h) {
                return false;
            }
            *g = Some(h);
        }
        s.send(Msg::Clip { text });
        true
    }

    pub fn send_msg(&self, m: Msg) -> bool {
        match self.session() {
            Some(s) => {
                s.send(m);
                true
            }
            None => false,
        }
    }

    pub fn send_pointer(&self, dx: i32, dy: i32) {
        if let Some(s) = self.session() {
            let d = Datagram::Move { dx: dx.clamp(-32768, 32767) as i16, dy: dy.clamp(-32768, 32767) as i16 };
            let _ = s.conn.send_datagram(proto::encode_datagram(&d).into());
        }
    }

    // ---------- Eşleştirme ----------

    pub fn pairing_info(&self) -> PairingInfo {
        let code = format!("{:06}", rand::random_range(0..1_000_000u32));
        *lk(&self.pair_code) = Some((code.clone(), Instant::now() + PAIR_CODE_TTL));
        lk(&self.pair_guard).wrong = 0;
        let port = self.port();
        let addrs: Vec<String> = discovery::local_ipv4s().into_iter().map(|ip| format!("{ip}:{port}")).collect();
        let uri = format!(
            "tbridge://pair?i={}&n={}&f={}&c={}&a={}",
            self.ident.id,
            pct_encode(&self.cfg.device_name),
            self.fp,
            code,
            addrs.join(",")
        );
        PairingInfo { uri, code, addrs, fingerprint: self.fp.clone(), name: self.cfg.device_name.clone() }
    }

    pub fn pair_uri(&self, uri: &str) -> Result<()> {
        let q = uri
            .strip_prefix("tbridge://pair?")
            .or_else(|| uri.strip_prefix("kopru://pair?"))
            .ok_or_else(|| anyhow!("geçersiz QR"))?;
        let mut map = HashMap::new();
        for kv in q.split('&') {
            if let Some((k, v)) = kv.split_once('=') {
                map.insert(k, pct_decode(v));
            }
        }
        let get = |k: &str| map.get(k).cloned().ok_or_else(|| anyhow!("QR'da '{k}' yok"));
        let srv = ServerInfo {
            id: get("i")?,
            name: get("n")?,
            fingerprint: get("f")?,
            addrs: get("a")?.split(',').filter(|s| !s.is_empty()).map(String::from).collect(),
            paired: false,
        };
        let code = get("c")?;
        *lk(&self.pending_pair) = Some((srv, code));
        self.nudge.notify_one();
        Ok(())
    }

    pub fn pair_code(&self, server_id: &str, code: &str) -> Result<()> {
        let srv = self
            .discovered()
            .into_iter()
            .find(|s| s.id == server_id)
            .ok_or_else(|| anyhow!("bilgisayar bulunamadı"))?;
        *lk(&self.pending_pair) = Some((srv, code.trim().to_string()));
        self.nudge.notify_one();
        Ok(())
    }

    pub fn nudge(&self) {
        self.nudge.notify_one();
    }

    // ---------- Giden dosyalar ----------

    fn default_peer(&self) -> Option<String> {
        self.session().map(|s| s.peer.id.clone()).or_else(|| lk(&self.peers).first().map(|p| p.id.clone()))
    }

    pub fn send_files(&self, files: Vec<FileSource>) -> Result<Vec<u64>> {
        let peer = self.default_peer().ok_or_else(|| anyhow!("eşleşmiş cihaz yok"))?;
        let mut ids = Vec::new();
        for src in files {
            // JS sayıları 2^53 altında tam kesin: arayüzde id kaybı olmasın.
            let id = rand::random::<u64>() & ((1u64 << 53) - 1);
            ids.push(id);
            self.put_transfer(TransferInfo {
                id,
                direction: Direction::Outgoing,
                name: src.name.clone(),
                size: src.size,
                done: 0,
                state: TransferState::Queued,
                speed: 0,
                detail: None,
            });
            lk(&self.queue).push(OutItem { id, peer: peer.clone(), src, paused: false, cancelled: false });
        }
        self.save_queue();
        self.out_notify.notify_one();
        Ok(ids)
    }

    fn is_outgoing(&self, id: u64) -> bool {
        lk(&self.queue).iter().any(|i| i.id == id)
    }

    fn pause_out(&self, id: u64, tell_peer: bool) {
        let mut found = false;
        for it in lk(&self.queue).iter_mut().filter(|i| i.id == id) {
            it.paused = true;
            found = true;
        }
        if !found {
            return;
        }
        self.save_queue();
        if let Some((aid, ctl)) = &*lk(&self.active_out)
            && *aid == id {
                ctl.store(PAUSE, Ordering::SeqCst);
            }
        if let Some(tx) = lk(&self.pending_accept).remove(&id) {
            let _ = tx.send(Accept::Cancelled);
        }
        self.patch_transfer(Direction::Outgoing, id, |t| {
            t.state = TransferState::Paused;
            t.speed = 0;
        });
        if tell_peer {
            self.send_msg(Msg::FilePause { id });
        }
    }

    fn resume_out(&self, id: u64) {
        let mut found = false;
        for it in lk(&self.queue).iter_mut().filter(|i| i.id == id && !i.cancelled) {
            it.paused = false;
            found = true;
        }
        if found {
            self.save_queue();
            self.patch_transfer(Direction::Outgoing, id, |t| t.state = TransferState::Queued);
            self.out_notify.notify_one();
        }
    }

    fn cancel_out(&self, id: u64, tell_peer: bool) {
        let connected = self.session().is_some();
        {
            let mut q = lk(&self.queue);
            if tell_peer && !connected {
                // Çevrimdışı: karşı tarafa bağlanınca bildirilecek.
                for it in q.iter_mut().filter(|i| i.id == id) {
                    it.cancelled = true;
                }
            } else {
                q.retain(|i| i.id != id);
            }
        }
        self.save_queue();
        if let Some((aid, ctl)) = &*lk(&self.active_out)
            && *aid == id {
                ctl.store(CANCEL, Ordering::SeqCst);
            }
        if let Some(tx) = lk(&self.pending_accept).remove(&id) {
            let _ = tx.send(Accept::Cancelled);
        }
        self.patch_transfer(Direction::Outgoing, id, |t| {
            t.state = TransferState::Cancelled;
            t.speed = 0;
        });
        if tell_peer && connected {
            self.send_msg(Msg::FileCancel { id });
        }
    }

    pub fn pause_transfer(&self, id: u64, dir: Direction) -> Result<()> {
        match dir {
            Direction::Outgoing => self.pause_out(id, true),
            Direction::Incoming => {
                if !self.send_msg(Msg::FilePause { id }) {
                    bail!("bağlı değil");
                }
                if let Some(ctl) = lk(&self.active_in).get(&id) {
                    ctl.store(PAUSE, Ordering::SeqCst);
                }
                self.patch_transfer(Direction::Incoming, id, |t| {
                    t.state = TransferState::Paused;
                    t.speed = 0;
                });
            }
        }
        Ok(())
    }

    pub fn resume_transfer(&self, id: u64, dir: Direction) -> Result<()> {
        match dir {
            Direction::Outgoing => self.resume_out(id),
            Direction::Incoming => {
                if !self.send_msg(Msg::FileResume { id }) {
                    bail!("bağlı değil");
                }
                self.patch_transfer(Direction::Incoming, id, |t| t.state = TransferState::Queued);
            }
        }
        Ok(())
    }

    pub fn cancel_transfer(&self, id: u64, dir: Direction) {
        match dir {
            Direction::Outgoing => self.cancel_out(id, true),
            Direction::Incoming => {
                let peer = self.current_peer().map(|p| p.id).or_else(|| self.default_peer());
                if let Some(s) = self.session() {
                    s.send(Msg::FileCancel { id });
                    self.cancel_in_local(&s, id);
                } else if let Some(peer) = peer {
                    let key = inc_key(&peer, id);
                    lk(&self.inc_persist).cancelled.push(key.clone());
                    self.save_inc();
                    self.discard_partial(&key, "");
                    self.patch_transfer(Direction::Incoming, id, |t| t.state = TransferState::Cancelled);
                }
            }
        }
    }

    async fn out_worker(self: Arc<Self>, s: Arc<Session>) {
        // Çevrimdışıyken iptal edilenleri bildir.
        let cancelled: Vec<u64> = {
            let mut q = lk(&self.queue);
            let ids = q.iter().filter(|i| i.peer == s.peer.id && i.cancelled).map(|i| i.id).collect();
            q.retain(|i| !(i.peer == s.peer.id && i.cancelled));
            ids
        };
        if !cancelled.is_empty() {
            self.save_queue();
            for id in cancelled {
                s.send(Msg::FileCancel { id });
            }
        }
        loop {
            if s.conn.close_reason().is_some() {
                return;
            }
            let next = lk(&self.queue).iter().find(|i| i.peer == s.peer.id && !i.paused && !i.cancelled).cloned();
            let Some(item) = next else {
                tokio::select! {
                    _ = self.out_notify.notified() => continue,
                    _ = s.conn.closed() => return,
                }
            };
            let id = item.id;
            match self.send_one(&s, &item).await {
                Ok(()) => {}
                Err(e) => {
                    if s.conn.close_reason().is_some() {
                        return;
                    }
                    lk(&self.pending_result).remove(&id);
                    if e.downcast_ref::<Interrupted>().is_some() {
                        // Duraklatma/iptal veya geçici kesinti: öğe kuyrukta kalır.
                        let still = lk(&self.queue).iter().any(|i| i.id == id && !i.paused && !i.cancelled);
                        if still {
                            self.patch_transfer(Direction::Outgoing, id, |t| {
                                t.state = TransferState::Queued;
                                t.speed = 0;
                            });
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                                _ = s.conn.closed() => return,
                            }
                        }
                        continue;
                    }
                    // Kalıcı hata (dosya okunamıyor vb.): kuyruktan çıkar.
                    log::warn!("gönderim hatası ({}): {e:#}", item.src.name);
                    lk(&self.queue).retain(|i| i.id != id);
                    self.save_queue();
                    self.patch_transfer(Direction::Outgoing, id, |t| {
                        t.state = TransferState::Failed;
                        t.speed = 0;
                        t.detail = Some(format!("{e:#}"));
                    });
                }
            }
        }
    }

    async fn open_outgoing(&self, src: &FileSource) -> Result<std::fs::File> {
        if self.cfg.download_dir.is_some() || cfg!(not(unix)) {
            let source = src.source.clone();
            tokio::task::spawn_blocking(move || std::fs::File::open(&source).with_context(|| source)).await?
        } else {
            let host = self.host.clone();
            let source = src.source.clone();
            let fd = tokio::task::spawn_blocking(move || host.open_outgoing(source)).await??;
            files::file_from_fd(fd)
        }
    }

    async fn send_one(&self, s: &Arc<Session>, item: &OutItem) -> Result<()> {
        let ctl = Arc::new(AtomicU8::new(RUN));
        *lk(&self.active_out) = Some((item.id, ctl.clone()));
        let r = self.send_one_inner(s, item, &ctl).await;
        // Yalnızca kendi kaydını temizle: eski oturumun işçisi yenisinin denetimini silmesin.
        let mut g = lk(&self.active_out);
        if g.as_ref().is_some_and(|(_, c)| Arc::ptr_eq(c, &ctl)) {
            *g = None;
        }
        r
    }

    async fn send_one_inner(&self, s: &Arc<Session>, item: &OutItem, ctl: &Arc<AtomicU8>) -> Result<()> {
        let id = item.id;
        let size = item.src.size;
        let (atx, arx) = oneshot::channel();
        lk(&self.pending_accept).insert(id, atx);
        self.patch_transfer(Direction::Outgoing, id, |t| {
            t.state = TransferState::Active;
            t.speed = 0;
            t.detail = None;
        });
        s.send(Msg::FileOffer { id, name: item.src.name.clone(), size });
        let accept = tokio::select! {
            r = arx => r.map_err(|_| anyhow!("teklif yanıtsız kaldı"))?,
            _ = s.conn.closed() => bail!("bağlantı koptu"),
            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                lk(&self.pending_accept).remove(&id);
                bail!("teklif zaman aşımı");
            }
        };
        let offset = match accept {
            Accept::Offset(o) => o.min(size),
            Accept::Cancelled => return Ok(()), // durum zaten güncellendi (pause/cancel)
            Accept::AlreadyDone(detail) => {
                self.finish_out(id, true, detail);
                return Ok(());
            }
            Accept::Failed(detail) => bail!("alıcı reddetti: {}", detail.unwrap_or_default()),
        };

        let file = self.open_outgoing(&item.src).await?;
        let (data_tx, mut data_rx) = mpsc::channel::<Vec<u8>>(PIPE_DEPTH);
        let (ret_tx, mut ret_rx) = mpsc::channel::<Vec<u8>>(PIPE_DEPTH + 2);
        let ctl_r = ctl.clone();
        // Disk okuma + blake3 ayrı iş parçacığında; ağ yazımıyla paralel akar.
        let reader_task = tokio::task::spawn_blocking(move || -> Result<Option<blake3::Hash>> {
            use std::io::Read;
            let mut reader = std::io::BufReader::with_capacity(IO_BUF, file);
            let mut hasher = blake3::Hasher::new();
            let mut pos = 0u64;
            if offset > 0 {
                let mut skip_buf = vec![0u8; CHUNK];
                while pos < offset {
                    if ctl_r.load(Ordering::Relaxed) != RUN {
                        return Ok(None);
                    }
                    let want = ((offset - pos) as usize).min(CHUNK);
                    let n = reader.read(&mut skip_buf[..want])?;
                    if n == 0 {
                        bail!("dosya kısalmış");
                    }
                    hasher.update(&skip_buf[..n]);
                    pos += n as u64;
                }
            }
            loop {
                if ctl_r.load(Ordering::Relaxed) != RUN {
                    return Ok(None);
                }
                let mut buf = ret_rx.try_recv().unwrap_or_else(|_| Vec::with_capacity(CHUNK));
                buf.resize(CHUNK, 0);
                let mut filled = 0usize;
                while filled < CHUNK {
                    let n = reader.read(&mut buf[filled..])?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                if filled == 0 {
                    break;
                }
                if pos + filled as u64 > size {
                    bail!("dosya gönderim sırasında büyüdü");
                }
                hasher.update(&buf[..filled]);
                pos += filled as u64;
                buf.truncate(filled);
                if data_tx.blocking_send(buf).is_err() {
                    return Ok(None);
                }
            }
            if pos != size {
                bail!("dosya boyutu değişti ({pos} / {size})");
            }
            Ok(Some(hasher.finalize()))
        });

        let (rtx, rrx) = oneshot::channel();
        lk(&self.pending_result).insert(id, rtx);
        let mut stream = s.conn.open_uni().await.map_err(intr)?;
        stream.write_all(&id.to_le_bytes()).await.map_err(intr)?;
        let mut done = offset;
        let mut tick = Instant::now();
        let mut tick_bytes = done;
        let mut ema_speed = 0u64;
        self.patch_transfer(Direction::Outgoing, id, |t| t.done = done);
        while let Some(buf) = data_rx.recv().await {
            match ctl.load(Ordering::SeqCst) {
                RUN => {}
                PAUSE => {
                    let _ = stream.reset(RESET_PAUSE.into());
                    drop(data_rx);
                    let _ = reader_task.await;
                    lk(&self.pending_result).remove(&id);
                    return Ok(());
                }
                _ => {
                    let _ = stream.reset(RESET_CANCEL.into());
                    drop(data_rx);
                    let _ = reader_task.await;
                    lk(&self.pending_result).remove(&id);
                    return Ok(());
                }
            }
            let n = buf.len();
            if let Err(e) = stream.write_all(&buf).await {
                drop(data_rx);
                let _ = reader_task.await;
                return Err(intr(e));
            }
            let _ = ret_tx.try_send(buf);
            done += n as u64;
            let el = tick.elapsed();
            if el >= PROGRESS_EVERY {
                let inst = ((done - tick_bytes) as f64 / el.as_secs_f64()) as u64;
                ema_speed = smooth_speed(ema_speed, inst);
                tick = Instant::now();
                tick_bytes = done;
                self.patch_transfer(Direction::Outgoing, id, |t| {
                    t.done = done;
                    t.speed = ema_speed;
                });
            }
        }
        // Son kez duraklat/iptal denetimi (okuyucu ctl nedeniyle erken çıktıysa).
        match ctl.load(Ordering::SeqCst) {
            PAUSE => {
                let _ = stream.reset(RESET_PAUSE.into());
                let _ = reader_task.await;
                lk(&self.pending_result).remove(&id);
                return Ok(());
            }
            CANCEL => {
                let _ = stream.reset(RESET_CANCEL.into());
                let _ = reader_task.await;
                lk(&self.pending_result).remove(&id);
                return Ok(());
            }
            _ => {}
        }
        let hash = match reader_task.await {
            Ok(Ok(Some(h))) => h,
            Ok(Ok(None)) => {
                let _ = stream.reset(RESET_CANCEL.into());
                lk(&self.pending_result).remove(&id);
                return Ok(());
            }
            Ok(Err(e)) => {
                let _ = stream.reset(RESET_CANCEL.into());
                return Err(e);
            }
            Err(e) => {
                let _ = stream.reset(RESET_CANCEL.into());
                return Err(e.into());
            }
        };
        if done != size {
            let _ = stream.reset(RESET_CANCEL.into());
            bail!("dosya boyutu değişti ({done} / {size})");
        }
        stream.write_all(hash.as_bytes()).await.map_err(intr)?;
        stream.finish().map_err(intr)?;
        self.patch_transfer(Direction::Outgoing, id, |t| {
            t.done = done;
            t.speed = 0;
        });
        let (ok, detail) = tokio::select! {
            r = rrx => r.map_err(|_| anyhow!("sonuç gelmedi"))?,
            _ = s.conn.closed() => bail!("bağlantı koptu"),
        };
        self.finish_out(id, ok, detail);
        Ok(())
    }

    fn finish_out(&self, id: u64, ok: bool, detail: Option<String>) {
        lk(&self.queue).retain(|i| i.id != id);
        self.save_queue();
        self.patch_transfer(Direction::Outgoing, id, |t| {
            t.state = if ok { TransferState::Done } else { TransferState::Failed };
            if ok {
                t.done = t.size;
            }
            t.speed = 0;
            t.detail = detail;
        });
    }

    // ---------- Gelen dosyalar ----------

    fn open_target(&self, key: &str, name: &str, size: u64) -> Result<(std::fs::File, u64)> {
        match &self.cfg.download_dir {
            Some(dir) => files::open_part(&PathBuf::from(dir), key, size),
            None => {
                let o = self.host.open_incoming(key.to_string(), name.to_string(), size)?;
                let f = files::file_from_fd(o.fd)?;
                let mut existing = o.existing;
                if existing > size {
                    f.set_len(0)?;
                    existing = 0;
                }
                Ok((f, existing))
            }
        }
    }

    fn finish_target(&self, key: &str, name: &str, ok: bool) -> Result<Option<String>> {
        match &self.cfg.download_dir {
            Some(dir) => files::finish_part(&PathBuf::from(dir), key, name, ok),
            None => Ok(self.host.complete_incoming(key.to_string(), ok)),
        }
    }

    fn discard_partial(&self, key: &str, name: &str) {
        if let Err(e) = self.finish_target(key, name, false) {
            log::warn!("yarım dosya silinemedi: {e:#}");
        }
    }

    async fn on_offer(self: &Arc<Self>, s: &Arc<Session>, id: u64, name: String, size: u64) -> Result<()> {
        if id == crate::screen::VIDEO_MAGIC || id == crate::camera::CAM_MAGIC {
            s.send(Msg::FileCancel { id });
            return Ok(());
        }
        {
            let inc = lk(&self.inc_open);
            if inc.contains_key(&id) || inc.len() >= 64 || lk(&self.active_in).contains_key(&id) {
                s.send(Msg::FileCancel { id });
                return Ok(());
            }
        }
        let key = inc_key(&s.peer.id, id);
        {
            let mut p = lk(&self.inc_persist);
            if let Some((_, path)) = p.completed.iter().find(|(k, _)| *k == key) {
                s.send(Msg::FileResult { id, ok: true, detail: Some(path.clone()) });
                return Ok(());
            }
            if let Some(i) = p.cancelled.iter().position(|k| *k == key) {
                p.cancelled.remove(i);
                drop(p);
                self.save_inc();
                s.send(Msg::FileCancel { id });
                return Ok(());
            }
        }
        let me = self.clone();
        let (k2, n2) = (key.clone(), name.clone());
        let (file, existing) = tokio::task::spawn_blocking(move || me.open_target(&k2, &n2, size)).await??;
        {
            let mut inc = lk(&self.inc_open);
            if inc.contains_key(&id) || inc.len() >= 64 || lk(&self.active_in).contains_key(&id) {
                drop(inc);
                drop(file);
                s.send(Msg::FileCancel { id });
                return Ok(());
            }
            inc.insert(id, IncOpen { file, key, name: name.clone(), size, offset: existing });
        }
        self.put_transfer(TransferInfo {
            id,
            direction: Direction::Incoming,
            name,
            size,
            done: existing,
            state: TransferState::Active,
            speed: 0,
            detail: None,
        });
        s.send(Msg::FileAccept { id, offset: existing });
        Ok(())
    }

    fn cancel_in_local(&self, _s: &Arc<Session>, id: u64) {
        let was_active = if let Some(ctl) = lk(&self.active_in).get(&id) {
            ctl.store(CANCEL, Ordering::SeqCst);
            true
        } else {
            false
        };
        // Akış etkin değilse yarım dosyayı hemen sil (etkinse receive_stream temizler).
        if !was_active {
            let open = lk(&self.inc_open).remove(&id);
            if !lk(&self.active_in).contains_key(&id) {
                let (key, name) = match open {
                    Some(o) => (o.key, o.name),
                    None => (inc_key(&_s.peer.id, id), String::new()),
                };
                self.discard_partial(&key, &name);
            }
        }
        self.patch_transfer(Direction::Incoming, id, |t| {
            t.state = TransferState::Cancelled;
            t.speed = 0;
        });
    }

    /// Telefon: PC'nin video akışını okur, kareleri `ScreenFrame` olayı olarak iletir.
    async fn receive_video(self: &Arc<Self>, s: &Arc<Session>, mut recv: RecvStream, cam: bool) -> Result<()> {
        use crate::screen::{FrameHeader, HEADER_LEN};
        loop {
            let mut hb = [0u8; HEADER_LEN];
            match recv.read_exact(&mut hb).await {
                Ok(()) => {}
                Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(()),
                Err(e) => return Err(e).context("video başlığı"),
            }
            let h = FrameHeader::decode(&hb).ok_or_else(|| anyhow!("geçersiz video çerçevesi"))?;
            let mut data = vec![0u8; h.len as usize];
            recv.read_exact(&mut data).await.context("video verisi")?;
            let recv_us = crate::screen::now_us();
            if cam {
                self.emit(Event::CamFrame { pts_us: h.pts_us, key: h.key, data });
            } else {
                // Alındı bildirimi: PC gerçek ağ/alıcı gecikmesini yalnızca bundan görür (QUIC tamponu yazmayı hemen onaylar).
                if s.has_cap(proto::CAP_SCREEN_TUNE) {
                    s.send(Msg::ScreenAck { pts_us: h.pts_us });
                }
                self.emit(Event::ScreenFrame { pts_us: h.pts_us, recv_us, key: h.key, data });
            }
        }
    }

    /// PC: kareyi geri basınç kapısından geçirip akış yazıcısına verir. false = atıldı (anahtar kare istenir).
    pub fn send_screen_frame(self: &Arc<Self>, pts_us: u64, key: bool, data: Vec<u8>) -> bool {
        self.send_video(&self.screen_out, crate::screen::VIDEO_MAGIC, proto::CAP_SCREEN, pts_us, key, data)
    }

    /// Telefon: kamera karesi (aynı kapı/çerçeveleme, farklı sihirli sayı).
    pub fn send_cam_frame(self: &Arc<Self>, pts_us: u64, key: bool, data: Vec<u8>) -> bool {
        self.send_video(&self.cam_out, crate::camera::CAM_MAGIC, proto::CAP_CAMERA, pts_us, key, data)
    }

    fn send_video(
        self: &Arc<Self>,
        slot: &Mutex<Option<ScreenOut>>,
        magic: u64,
        cap: &str,
        pts_us: u64,
        key: bool,
        data: Vec<u8>,
    ) -> bool {
        use crate::screen::{FrameHeader, Offer};
        let Some(s) = self.session() else { return false };
        if !s.has_cap(cap) || data.len() > crate::screen::MAX_FRAME_BYTES {
            return false;
        }
        let mut g = lk(slot);
        // Yazıcı görevi öldüyse (yazım hatası) yuva zehirli kalmasın: sıfırla, yeni akış + anahtar kare.
        let recovering = reset_if_dead(&mut g);
        if g.is_none() {
            let (tx, mut rx) = mpsc::unbounded_channel::<(FrameHeader, Vec<u8>)>();
            let ack = cap == proto::CAP_SCREEN && s.has_cap(proto::CAP_SCREEN_TUNE);
            let gate = Arc::new(Mutex::new(if recovering { crate::screen::Gate::awaiting_key(ack) } else { crate::screen::Gate::with_ack(ack) }));
            let (gate2, conn) = (gate.clone(), s.conn.clone());
            self.rt.spawn(async move {
                let Ok(mut stream) = conn.open_uni().await else { return };
                if stream.write_all(&magic.to_le_bytes()).await.is_err() {
                    return;
                }
                while let Some((h, data)) = rx.recv().await {
                    let ok = stream.write_all(&h.encode()).await.is_ok() && stream.write_all(&data).await.is_ok();
                    lk(&gate2).done();
                    if !ok {
                        break;
                    }
                }
                let _ = stream.finish();
            });
            *g = Some(ScreenOut { tx, gate });
        }
        let out = g.as_ref().unwrap();
        let offer = lk(&out.gate).offer(pts_us, key, data.len() as u32);
        if offer == Offer::Drop {
            return false;
        }
        if out.tx.send((FrameHeader { pts_us, key, len: data.len() as u32 }, data)).is_err() {
            *g = None; // sonraki kare yeni akış açar
            return false;
        }
        true
    }

    /// Telefon: (anahtar kare isteniyor mu, gönderim kuyruğu gecikmesi ms).
    pub fn cam_feedback(&self, newest_pts_us: u64) -> (bool, u64) {
        match lk(&self.cam_out).as_ref() {
            Some(o) => {
                let mut g = lk(&o.gate);
                (g.take_want_key(), g.backlog_ms(newest_pts_us))
            }
            None => (false, 0),
        }
    }

    pub fn end_cam_stream(&self) {
        *lk(&self.cam_out) = None;
    }

    /// PC: bekleyen kareler nedeniyle kodlayıcıdan anahtar kare istenmeli mi, ve gönderim gecikmesi (ms).
    pub fn screen_feedback(&self, newest_pts_us: u64) -> (bool, u64) {
        match lk(&self.screen_out).as_ref() {
            Some(o) => {
                let mut g = lk(&o.gate);
                (g.take_want_key(), g.backlog_ms(newest_pts_us))
            }
            None => (false, 0),
        }
    }

    /// PC: üretim öncesi ayrıntılı geri bildirim (şimdi = `screen::now_us` saatinde).
    pub fn screen_feedback_ex(&self, now_us: u64) -> ScreenFeedbackEx {
        let phone = lk(&self.phone_stats).filter(|(t, _)| t.elapsed() < Duration::from_secs(3)).map(|(_, r)| r);
        match lk(&self.screen_out).as_ref() {
            Some(o) => {
                let mut g = lk(&o.gate);
                ScreenFeedbackEx {
                    want_key: g.take_want_key(),
                    lag_ms: g.lag_ms(now_us),
                    inflight_bytes: g.inflight_bytes(),
                    pending: g.pending() as u32,
                    dropped_total: g.dropped,
                    ack_mode: g.ack_mode(),
                    phone,
                }
            }
            None => ScreenFeedbackEx { phone, ..Default::default() },
        }
    }

    /// Telefon: saat senkronu döngüsünü aç/kapat (görüntüleme sürerken ~1 sn'de bir ping; başta sık).
    pub fn screen_sync(self: &Arc<Self>, on: bool) {
        let was = self.sync_on.swap(on, Ordering::SeqCst);
        if !on || was {
            return;
        }
        lk(&self.clock).clear();
        let me = self.clone();
        self.rt.spawn(async move {
            let mut n = 0u32;
            while me.sync_on.load(Ordering::SeqCst) {
                let Some(s) = me.session() else { break };
                if s.has_cap(proto::CAP_SCREEN_TUNE) {
                    let seq = me.sync_seq.fetch_add(1, Ordering::Relaxed) as u32;
                    s.send(Msg::ScreenPing { seq, t0_us: crate::screen::now_us() });
                }
                n += 1;
                sleep(if n < 8 { Duration::from_millis(150) } else { Duration::from_millis(1000) }).await;
            }
            me.sync_on.store(false, Ordering::SeqCst);
        });
    }

    pub fn screen_clock(&self) -> ScreenClock {
        match lk(&self.clock).best() {
            Some((rtt, off)) => ScreenClock { valid: true, offset_us: off, rtt_us: rtt },
            None => ScreenClock::default(),
        }
    }

    /// Mutlak işaretçi: `screen-tune` duyuran PC'ye datagram (kayıp olabilir, kuyrukta beklemez), diğerine kontrol mesajı.
    pub fn send_screen_pointer_fast(&self, x: f32, y: f32, monitor: u32) -> bool {
        let Some(s) = self.session() else { return false };
        if !s.has_cap(proto::CAP_SCREEN) {
            return false;
        }
        if s.has_cap(proto::CAP_SCREEN_TUNE) {
            let d = Datagram::Abs { x, y, monitor: monitor.min(255) as u8 };
            return s.conn.send_datagram(proto::encode_datagram(&d).into()).is_ok();
        }
        s.send(Msg::ScreenPointer { x, y, monitor });
        true
    }

    /// PC: paylaşım bitti; video akışı kapatılır (yeni oturum yeni akış açar).
    pub fn end_screen_stream(&self) {
        *lk(&self.screen_out) = None;
    }

    async fn receive_stream(self: &Arc<Self>, s: &Arc<Session>, mut recv: RecvStream) -> Result<()> {
        let mut idb = [0u8; 8];
        recv.read_exact(&mut idb).await?;
        let id = u64::from_le_bytes(idb);
        if id == crate::screen::VIDEO_MAGIC {
            return self.receive_video(s, recv, false).await;
        }
        if id == crate::camera::CAM_MAGIC {
            return self.receive_video(s, recv, true).await;
        }
        let ctl = Arc::new(AtomicU8::new(RUN));
        lk(&self.active_in).insert(id, ctl.clone());
        let Some(open) = lk(&self.inc_open).remove(&id) else {
            lk(&self.active_in).remove(&id);
            let _ = recv.stop(RESET_CANCEL.into());
            bail!("bilinmeyen aktarım {id}");
        };
        let IncOpen { file, key, name, size, offset } = open;
        // Dosya tanıtıcısı receive_body içinde kapanır (Windows'ta yeniden adlandırma için şart).
        let r = self.receive_body(&mut recv, file, size, offset, id, &ctl).await;
        lk(&self.active_in).remove(&id);
        match r {
            Ok(true) => {
                let me = self.clone();
                let (k, n) = (key.clone(), name.clone());
                let path = tokio::task::spawn_blocking(move || me.finish_target(&k, &n, true)).await??;
                {
                    let mut p = lk(&self.inc_persist);
                    p.completed.push((key.clone(), path.clone().unwrap_or_default()));
                    let len = p.completed.len();
                    if len > 500 {
                        p.completed.drain(..len - 500);
                    }
                }
                self.save_inc();
                s.send(Msg::FileResult { id, ok: true, detail: path.clone() });
                self.patch_transfer(Direction::Incoming, id, |t| {
                    t.state = TransferState::Done;
                    t.done = t.size;
                    t.speed = 0;
                    t.detail = path;
                });
            }
            Ok(false) => {
                // Hash uyuşmadı: sil, gönderene bildir.
                self.discard_partial(&key, &name);
                s.send(Msg::FileResult { id, ok: false, detail: Some("doğrulama hatası".into()) });
                self.patch_transfer(Direction::Incoming, id, |t| {
                    t.state = TransferState::Failed;
                    t.speed = 0;
                    t.detail = Some("doğrulama hatası".into());
                });
            }
            Err(e) => {
                if ctl.load(Ordering::SeqCst) == CANCEL {
                    self.discard_partial(&key, &name);
                    let _ = recv.stop(RESET_CANCEL.into());
                } else {
                    // Duraklatma/kopma: yarım dosya korunur, devam edilebilir.
                    self.patch_transfer(Direction::Incoming, id, |t| {
                        if t.state == TransferState::Active {
                            t.state = TransferState::Queued;
                        }
                        t.speed = 0;
                    });
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Ok(true): tamam ve doğrulandı; Ok(false): hash uyuşmadı; Err: kesildi.
    async fn receive_body(&self, recv: &mut RecvStream, file: std::fs::File, size: u64, offset: u64, id: u64, ctl: &AtomicU8) -> Result<bool> {
        enum WriteMsg {
            Data(Vec<u8>),
            Finish,
        }
        let (data_tx, mut data_rx) = mpsc::channel::<WriteMsg>(PIPE_DEPTH);
        let (ret_tx, mut ret_rx) = mpsc::channel::<Vec<u8>>(PIPE_DEPTH + 2);
        // Disk yazımı + blake3 tek bloklayıcı iş parçacığında 2 MB tamponla akar; ağ okuması disk beklemez.
        let writer_task = tokio::task::spawn_blocking(move || -> Result<Option<blake3::Hash>> {
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut file = file;
            let mut hasher = blake3::Hasher::new();
            file.seek(SeekFrom::Start(0))?;
            if offset > 0 {
                let mut reader = std::io::BufReader::with_capacity(IO_BUF, &mut file);
                let mut skip_buf = vec![0u8; CHUNK];
                let mut pos = 0u64;
                while pos < offset {
                    let want = ((offset - pos) as usize).min(CHUNK);
                    let n = reader.read(&mut skip_buf[..want])?;
                    if n == 0 {
                        bail!("yarım dosya kısalmış");
                    }
                    hasher.update(&skip_buf[..n]);
                    pos += n as u64;
                }
            }
            file.set_len(offset)?;
            file.seek(SeekFrom::Start(offset))?;
            let mut writer = std::io::BufWriter::with_capacity(IO_BUF, file);
            while let Some(msg) = data_rx.blocking_recv() {
                match msg {
                    WriteMsg::Data(buf) => {
                        hasher.update(&buf);
                        writer.write_all(&buf)?;
                        let _ = ret_tx.try_send(buf);
                    }
                    WriteMsg::Finish => {
                        writer.flush()?;
                        let file = writer.into_inner().map_err(|e| e.into_error())?;
                        file.sync_all()?;
                        drop(file);
                        return Ok(Some(hasher.finalize()));
                    }
                }
            }
            let _ = writer.flush();
            Ok(None)
        });

        let mut done = offset;
        let mut tick = Instant::now();
        let mut tick_bytes = done;
        let mut ema_speed = 0u64;
        while done < size {
            let want = ((size - done) as usize).min(CHUNK);
            let mut buf = ret_rx.try_recv().unwrap_or_else(|_| Vec::with_capacity(CHUNK));
            buf.resize(want, 0);
            let mut filled = 0usize;
            while filled < want {
                if ctl.load(Ordering::SeqCst) != RUN {
                    if filled > 0 {
                        buf.truncate(filled);
                        let _ = data_tx.send(WriteMsg::Data(buf)).await;
                    }
                    drop(data_tx);
                    let _ = writer_task.await;
                    bail!("durduruldu");
                }
                let n = match recv.read(&mut buf[filled..want]).await {
                    Ok(Some(n)) => n,
                    Ok(None) => {
                        if filled > 0 {
                            buf.truncate(filled);
                            let _ = data_tx.send(WriteMsg::Data(buf)).await;
                        }
                        drop(data_tx);
                        let _ = writer_task.await;
                        bail!("akış erken bitti");
                    }
                    Err(e) => {
                        if filled > 0 {
                            buf.truncate(filled);
                            let _ = data_tx.send(WriteMsg::Data(buf)).await;
                        }
                        drop(data_tx);
                        let _ = writer_task.await;
                        return Err(e.into());
                    }
                };
                filled += n;
                done += n as u64;
                let el = tick.elapsed();
                if el >= PROGRESS_EVERY {
                    let inst = ((done - tick_bytes) as f64 / el.as_secs_f64()) as u64;
                    ema_speed = smooth_speed(ema_speed, inst);
                    tick = Instant::now();
                    tick_bytes = done;
                    self.patch_transfer(Direction::Incoming, id, |t| {
                        t.done = done;
                        t.speed = ema_speed;
                        t.state = TransferState::Active;
                    });
                }
            }
            if data_tx.send(WriteMsg::Data(buf)).await.is_err() {
                drop(data_tx);
                writer_task.await??;
                bail!("disk yazıcısı kapandı");
            }
        }
        let mut trailer = [0u8; 32];
        if let Err(e) = recv.read_exact(&mut trailer).await {
            drop(data_tx);
            let _ = writer_task.await;
            return Err(e.into());
        }
        if data_tx.send(WriteMsg::Finish).await.is_err() {
            drop(data_tx);
            writer_task.await??;
            bail!("disk yazıcısı kapandı");
        }
        drop(data_tx);
        let hash = writer_task.await??.ok_or_else(|| anyhow!("yazıcı erken kapandı"))?;
        Ok(hash.as_bytes() == &trailer)
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_endpoint();
    }

    /// Kapatır ve kapatılan uç noktayı döndürür; çağıran `wait_idle` ile CONNECTION_CLOSE'un
    /// gerçekten gönderilmesini bekleyebilir.
    pub(crate) fn shutdown_endpoint(&self) -> Option<Endpoint> {
        self.stopped.store(true, Ordering::SeqCst);
        self.nudge.notify_one();
        if let Some(s) = lk(&self.session).take() {
            s.conn.close(0u32.into(), b"shutdown");
        }
        self.scan_gen.fetch_add(1, Ordering::SeqCst);
        *lk(&self.browser) = None;
        *lk(&self.advertiser) = None;
        let ep = lk(&self.endpoint).take();
        if let Some(ep) = &ep {
            ep.close(0u32.into(), b"shutdown");
        }
        ep
    }
}

/// Tek adrese el sıkışma + Hello/Welcome. İç `Err(reason)`: karşı taraf reddetti.
#[allow(clippy::type_complexity)]
async fn dial(
    ep: Endpoint,
    cc: quinn::ClientConfig,
    addr: SocketAddr,
    hello: Vec<u8>,
) -> Result<std::result::Result<(Connection, SendStream, RecvStream, String, String, Platform, Vec<String>), String>> {
    let attempt = async {
        let conn = ep.connect_with(cc, addr, "kopru")?.await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(&hello).await?;
        match proto::read_msg(&mut recv).await? {
            Some(Msg::Welcome { id, name, platform, caps }) => Ok::<_, anyhow::Error>(Ok((conn, send, recv, id, name, platform, caps))),
            Some(Msg::Reject { reason }) => Ok(Err(reason)),
            other => bail!("beklenmeyen yanıt: {other:?}"),
        }
    };
    match timeout(CONNECT_TIMEOUT, attempt).await {
        Ok(r) => r,
        Err(_) => Err(anyhow!("{addr}: zaman aşımı")),
    }
}

fn sanitize_peer_id(raw: &str, fp: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if clean.is_empty() {
        fp.chars().take(16).collect()
    } else {
        clean
    }
}

fn clip_hash(text: &str) -> blake3::Hash {
    // Windows panosu CRLF yazar; satır sonu farkı döngü yaratmasın diye LF'ye indirgenir.
    if text.contains('\r') {
        blake3::hash(text.replace("\r\n", "\n").as_bytes())
    } else {
        blake3::hash(text.as_bytes())
    }
}

fn smooth_speed(prev: u64, inst: u64) -> u64 {
    if prev == 0 {
        inst
    } else {
        (prev.saturating_mul(65) + inst.saturating_mul(35)) / 100
    }
}

fn inc_key(peer: &str, id: u64) -> String {
    format!("{peer}-{id:016x}")
}

/// Eşleştirme kaba kuvvet koruması: IP başına hata sayacı + üstel bekleme; koda ait toplam yanlış sayısı.
#[derive(Default)]
struct PairGuard {
    wrong: u32,
    ips: HashMap<std::net::IpAddr, (u32, Option<Instant>)>,
}

impl PairGuard {
    fn strikes(&self, ip: std::net::IpAddr) -> u32 {
        self.ips.get(&ip).map(|e| e.0).unwrap_or(0)
    }
    fn locked_for(&self, ip: std::net::IpAddr, now: Instant) -> Option<Duration> {
        let until = self.ips.get(&ip)?.1?;
        (until > now).then(|| until - now)
    }
    /// Hata kaydeder; 2. hatadan sonra bekleme başlar (30 sn, 60, 120 ... en çok 10 dk).
    fn on_failure(&mut self, ip: std::net::IpAddr, now: Instant) -> Option<Duration> {
        if self.ips.len() > 512 {
            self.ips.retain(|_, e| e.1.is_some_and(|u| u > now));
        }
        let e = self.ips.entry(ip).or_insert((0, None));
        e.0 += 1;
        if e.0 >= 2 {
            let d = (PAIR_BACKOFF_BASE * 2u32.saturating_pow(e.0 - 2)).min(PAIR_BACKOFF_CAP);
            e.1 = Some(now + d);
            Some(d)
        } else {
            None
        }
    }
    fn on_success(&mut self, ip: std::net::IpAddr) {
        self.ips.remove(&ip);
        self.wrong = 0;
    }
}

fn constant_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.trim().as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn pct_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn pct_decode(s: &str) -> String {
    // Bayt düzeyinde çözülür: "%" ardından çok baytlı karakter gelse de dilimleme paniği olmaz.
    fn hex(c: u8) -> Option<u8> {
        (c as char).to_digit(16).map(|d| d as u8)
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pct() {
        let n = "Taha'nın PC'si & ğ";
        assert_eq!(pct_decode(&pct_encode(n)), n);
        assert!(constant_eq("123456", " 123456 "));
        assert!(!constant_eq("123456", "123457"));
        assert!(!constant_eq("123456", "12345"));
        // Bozuk/kötü niyetli girdi panik yaratmamalı.
        assert_eq!(pct_decode("%ğ1%"), "%ğ1%");
        assert_eq!(pct_decode("a%2"), "a%2");
        assert_eq!(pct_decode("%41"), "A");
    }

    #[test]
    fn pair_guard_backoff_doubles_and_caps() {
        let ip: std::net::IpAddr = "10.0.0.5".parse().unwrap();
        let t0 = Instant::now();
        let mut g = PairGuard::default();
        assert_eq!(g.on_failure(ip, t0), None);
        assert_eq!(g.locked_for(ip, t0), None);
        assert_eq!(g.on_failure(ip, t0), Some(Duration::from_secs(30)));
        assert!(g.locked_for(ip, t0 + Duration::from_secs(10)).is_some());
        assert!(g.locked_for(ip, t0 + Duration::from_secs(31)).is_none());
        assert_eq!(g.on_failure(ip, t0), Some(Duration::from_secs(60)));
        for _ in 0..20 {
            g.on_failure(ip, t0);
        }
        assert_eq!(g.on_failure(ip, t0), Some(PAIR_BACKOFF_CAP));
        let other: std::net::IpAddr = "10.0.0.6".parse().unwrap();
        assert!(g.locked_for(other, t0).is_none());
        g.on_success(ip);
        assert!(g.locked_for(ip, t0).is_none());
    }
}
