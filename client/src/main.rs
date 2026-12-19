use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use tokio::sync::mpsc as tokio_mpsc;
use vwf_client::audio::{self, GlitchCounter};
use vwf_client::call::{AudioEngine, AudioSettings, Call, CallEvent};
use vwf_client::jitter::Delay;
use vwf_client::known_servers::{self, KnownServers};
use vwf_client::net::{CertificateChanged, Trust};
use vwf_client::pipeline::{Mixer, TxMode, TxSettings, TxState};
use vwf_client::screen::ShareSettings;
use vwf_proto::PeerId;

/// Поигрулькины: голосовой чат (консольный клиент).
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Показать микрофоны и устройства вывода.
    Devices,
    /// Найти серверы в локальной сети.
    Discover,
    /// Что можно показать при демонстрации экрана (для `connect --share`).
    Screens,
    /// Проверка звука без сети: микрофон → Opus → джиттер-буфер → динамики.
    /// Говорите в микрофон (лучше в наушниках) и слушайте себя.
    Loopback {
        #[command(flatten)]
        audio: AudioArgs,
        /// Имитация потери пакетов, %.
        #[arg(long, default_value_t = 0.0)]
        sim_loss: f32,
        /// Имитация неравномерной задержки сети: случайно от 0 до N мс.
        #[arg(long, default_value_t = 0)]
        sim_jitter_ms: u32,
    },
    /// Подключиться к серверу.
    Connect {
        /// Адрес сервера: IP или имя, порт можно не указывать (например 192.168.1.10).
        server: String,
        /// Ваше имя, которое увидят остальные.
        #[arg(long, short)]
        name: String,
        /// Секрет хоста, если сервер запущен с `--admin-token`.
        #[arg(long)]
        admin_token: Option<String>,
        /// Пароль комнаты, если хост его задал.
        #[arg(long)]
        password: Option<String>,
        /// Сертификат сервера изменился, и вы уверены, что это не подмена
        /// (хост подтвердил новый код): запомнить новый и подключиться.
        #[arg(long)]
        trust_new_certificate: bool,
        /// Показать экран остальным: идентификатор из `screens`
        /// (без значения — первый экран).
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        share: Option<String>,
        /// Наибольшая высота кадра демонстрации (0 — как на экране).
        #[arg(long, default_value_t = 1080)]
        share_height: u32,
        /// Кадров в секунду для демонстрации.
        #[arg(long, default_value_t = 30)]
        share_fps: u32,
        #[command(flatten)]
        audio: AudioArgs,
    },
}

#[derive(Args)]
struct AudioArgs {
    /// Микрофон (часть имени из `devices`). По умолчанию — системный.
    #[arg(long)]
    input: Option<String>,
    /// Устройство вывода (часть имени из `devices`). По умолчанию — системное.
    #[arg(long)]
    output: Option<String>,
    /// Битрейт голоса, кбит/с.
    #[arg(long, default_value_t = 32)]
    bitrate: i32,
    /// Порог активации голосом, dBFS: тише — не передаём.
    #[arg(long, default_value_t = -45.0, allow_negative_numbers = true)]
    vad_db: f32,
    /// Передавать всегда, без активации голосом.
    #[arg(long)]
    no_vad: bool,
    /// Отключить шумоподавление.
    #[arg(long)]
    no_denoise: bool,
    /// Без автоусиления тихого голоса.
    #[arg(long)]
    no_agc: bool,
    /// Без эхоподавления.
    #[arg(long)]
    no_aec: bool,
    /// Постоянная задержка джиттер-буфера, мс. По умолчанию подстраивается под сеть
    /// сама: в локальной сети это ~10 мс, в плохом Wi-Fi больше.
    #[arg(long)]
    jitter_ms: Option<u32>,
    /// Сколько звука держать готовым для звуковой карты, мс. Если появляются
    /// сбои вывода (щелчки), увеличьте до 30–40.
    #[arg(long, default_value_t = 30)]
    playback_ms: u32,
    /// Без звуков событий (кто-то вошёл или вышел).
    #[arg(long)]
    no_cues: bool,
}

impl AudioArgs {
    fn settings(&self) -> AudioSettings {
        AudioSettings {
            input: self.input.clone(),
            output: self.output.clone(),
            tx: TxSettings { bitrate: self.bitrate.clamp(6, 128) * 1000 },
            jitter: match self.jitter_ms {
                Some(ms) => Delay::Fixed(ms as f64),
                None => Delay::default(),
            },
            playback_ms: self.playback_ms,
            cues: !self.no_cues,
            deafened: false,
        }
    }

    fn tx_state(&self) -> Arc<TxState> {
        let mode = if self.no_vad { TxMode::Always } else { TxMode::Voice };
        let state = TxState::new(mode, self.vad_db);
        state.set_noise_suppression(!self.no_denoise);
        state.set_agc(!self.no_agc);
        state.set_echo_cancellation(!self.no_aec);
        Arc::new(state)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Подробный журнал для диагностики: `set RUST_LOG=debug` перед запуском.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    match Cli::parse().command {
        Command::Devices => audio::list_devices(),
        Command::Discover => discover().await,
        Command::Screens => {
            for source in vwf_client::screen::sources()? {
                println!("{}  —  {}", source.id, source.name);
            }
            Ok(())
        }
        Command::Loopback { audio, sim_loss, sim_jitter_ms } => {
            loopback(audio, sim_loss, sim_jitter_ms).await
        }
        Command::Connect {
            server,
            name,
            admin_token,
            password,
            trust_new_certificate,
            share,
            share_height,
            share_fps,
            audio,
        } => {
            let share = share
                .map(|source| (source, ShareSettings { max_height: share_height, fps: share_fps }));
            let credentials = vwf_client::net::Credentials {
                admin_token: admin_token.as_deref(),
                password: password.as_deref(),
            };
            connect(&server, &name, credentials, trust_new_certificate, share, audio).await
        }
    }
}

async fn discover() -> anyhow::Result<()> {
    println!("Ищу серверы в локальной сети...");
    let servers = vwf_client::discovery::discover(Duration::from_secs(1)).await?;
    if servers.is_empty() {
        println!(
            "Ничего не найдено. Сервер запущен? Брандмауэр пропускает UDP-порт {}?",
            vwf_proto::DISCOVERY_PORT
        );
    }
    for server in servers {
        let note =
            if server.compatible { "" } else { "  (другая версия программы)" };
        println!("  {}  —  {}  —  участников: {}{note}", server.name, server.address, server.users);
    }
    Ok(())
}

async fn loopback(args: AudioArgs, sim_loss: f32, sim_jitter_ms: u32) -> anyhow::Result<()> {
    // Сеть создаём до звука, а микшер подключаем к ней сразу после запуска.
    let mixer_slot: Arc<std::sync::OnceLock<Arc<Mixer>>> = Arc::default();
    let network = SimulatedNetwork::spawn(mixer_slot.clone(), sim_loss, sim_jitter_ms);
    let audio = AudioEngine::start(&args.settings(), args.tx_state(), move |seq, opus| {
        network.send(seq, opus)
    })?;
    let _ = mixer_slot.set(audio.mixer.clone());
    print_devices(&audio);
    let names = HashMap::from([(LOOPBACK_ID, "вы".to_string())]);

    println!("Говорите — вы должны слышать себя с небольшой задержкой.");
    println!("Если голос не передаётся, подберите порог --vad-db по индикатору ниже.");
    println!("{COMMANDS_HELP}\n");

    let mut glitches = glitch_counters(&audio);
    let mut glitch_check = tokio::time::interval(GLITCH_REPORT_INTERVAL);
    let mut commands = spawn_stdin_reader();
    let mut meter = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            _ = meter.tick() => print_meter(&audio.tx_state),
            _ = glitch_check.tick() => report_glitches(&mut glitches, true),
            Some(cmd) = commands.recv() => handle_command(&cmd, &audio, &names),
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    println!();
    Ok(())
}

async fn connect(
    server: &str,
    name: &str,
    credentials: vwf_client::net::Credentials<'_>,
    trust_new_certificate: bool,
    share: Option<(String, ShareSettings)>,
    args: AudioArgs,
) -> anyhow::Result<()> {
    println!("Подключаюсь к {server}...");
    let known_path = known_servers::default_path();
    let known = Mutex::new(KnownServers::load(&known_path));
    let (events_tx, mut events) = tokio_mpsc::unbounded_channel();
    let on_event = move |event| {
        let _ = events_tx.send(event);
    };
    let settings = args.settings();
    let tx_state = args.tx_state();
    // Новый сертификат принимаем не больше одного раза за запуск.
    let invite = vwf_nat::invite::looks_like_invite(server);
    let mut accept_new_certificate = trust_new_certificate && !invite;
    let mut call = loop {
        let trust = Trust::Known(&known);
        let result = Call::start_paused(
            server,
            name,
            credentials,
            trust,
            &settings,
            tx_state.clone(),
            on_event.clone(),
        )
        .await;
        match result {
            Ok(call) => break call,
            Err(e) => match e.downcast_ref::<CertificateChanged>() {
                Some(changed) if accept_new_certificate => {
                    accept_new_certificate = false;
                    println!("Запоминаю новый сертификат сервера {}.", changed.address);
                    known.lock().unwrap().remember(&changed.address, &changed.presented)?;
                }
                Some(_) => {
                    println!("ВНИМАНИЕ: {e}.");
                    if invite {
                        anyhow::bail!("сертификат сервера не совпадает с приглашением");
                    }
                    println!(
                        "Если хост подтвердил новый код, подключитесь с --trust-new-certificate \
                         (запомненные сертификаты: {}).",
                        known_path.display()
                    );
                    return Err(e);
                }
                None => return Err(e),
            },
        }
    };
    println!("Подключено. Код сервера: {}", vwf_proto::short_fingerprint(&call.fingerprint));
    if call.me().admin {
        println!("Вы хост этой комнаты.");
    }
    print_devices(&call.audio);

    let mut names: HashMap<PeerId, String> =
        call.peers().into_iter().map(|p| (p.id, p.name)).collect();
    let mut server_muted = false;
    if names.is_empty() {
        println!("В комнате пока никого нет.");
    } else {
        let list: Vec<&str> = names.values().map(String::as_str).collect();
        println!("В комнате: {}", list.join(", "));
    }

    if let Some((source, settings)) = share {
        let source = if source.is_empty() {
            let first = vwf_client::screen::sources()?.into_iter().next();
            first.map(|s| s.id).ok_or_else(|| anyhow::anyhow!("нечего показывать"))?
        } else {
            source
        };
        call.start_share(&source, settings)?;
        println!("Показываю экран ({source}). Пока никто не смотрит, экран не снимается.");
    }

    let history = call.chat();
    call.begin_events();
    if !history.is_empty() {
        println!("Последние сообщения в чате:");
        for message in history.iter().skip(history.len().saturating_sub(10)) {
            print_chat(message);
        }
    }

    println!("{COMMANDS_HELP}");
    println!("t текст — написать в чат.");
    println!("cam — включить или выключить камеру (без камеры: VWF_FAKE_CAMERA=1).\n");
    let mut glitches = glitch_counters(&call.audio);
    let mut glitch_check = tokio::time::interval(GLITCH_REPORT_INTERVAL);
    let mut commands = spawn_stdin_reader();
    loop {
        tokio::select! {
            _ = glitch_check.tick() => report_glitches(&mut glitches, false),
            Some(event) = events.recv() => match event {
                CallEvent::PeerJoined(peer) => {
                    println!("→ {} подключился", peer.name);
                    names.insert(peer.id, peer.name);
                }
                CallEvent::PeerLeft(id) => {
                    let name = names.remove(&id).unwrap_or_else(|| format!("#{id}"));
                    println!("← {name} отключился");
                }
                CallEvent::PeerUpdated(peer) if peer.id == call.my_id => {
                    if peer.server_muted != server_muted {
                        server_muted = peer.server_muted;
                        println!("{}", if server_muted {
                            "Хост заглушил вас: остальные вас не слышат."
                        } else {
                            "Хост вернул вам голос."
                        });
                    }
                }
                CallEvent::PeerUpdated(_) => {}
                CallEvent::Chat(message) => print_chat(&message),
                CallEvent::Viewers(count) => println!("Ваш экран смотрят: {count}"),
                CallEvent::ShareStopped(reason) => println!("Демонстрация прервалась: {reason}"),
                CallEvent::CameraViewers(layers) => {
                    println!("Вашу камеру смотрят (по слоям, от маленького): {layers:?}");
                }
                CallEvent::CameraStopped(reason) => println!("Камера отключилась: {reason}"),
                CallEvent::ScreenPacket { .. }
                | CallEvent::CameraPacket { .. }
                | CallEvent::Avatar { .. } => {}
                CallEvent::Ended { reason, .. } => {
                    println!("Звонок завершён: {reason}.");
                    break;
                }
            },
            Some(cmd) = commands.recv() => {
                if let Some(text) = cmd.strip_prefix("t ") {
                    call.send_chat(text);
                    continue;
                }
                if cmd.trim() == "cam" {
                    toggle_camera(&call);
                    continue;
                }
                handle_command(&cmd, &call.audio, &names);
                call.sync_status();
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    call.hang_up().await;
    Ok(())
}

/// `cam` — включить первую камеру (или выключить включённую). Без
/// веб-камеры: `VWF_FAKE_CAMERA=1` — проверочная картинка.
fn toggle_camera(call: &Call) {
    if call.camera_on() {
        call.stop_camera();
        println!("Камера выключена.");
        return;
    }
    let camera = match vwf_client::camera::cameras() {
        Ok(list) => list.into_iter().next(),
        Err(e) => {
            println!("Камеры недоступны: {e:#}");
            return;
        }
    };
    let Some(camera) = camera else {
        println!("Камер нет. Проверочная картинка — переменная VWF_FAKE_CAMERA=1.");
        return;
    };
    match call.start_camera(&camera.id) {
        Ok(()) => println!("Камера включена: {}", camera.name),
        Err(e) => println!("Камера не включилась: {e:#}"),
    }
}

/// Как часто сообщать о сбоях звука (чтобы не засорять консоль).
const GLITCH_REPORT_INTERVAL: Duration = Duration::from_secs(5);

fn glitch_counters(audio: &AudioEngine) -> [GlitchCounter; 2] {
    [
        GlitchCounter::new("микрофон", audio.capture().glitches.clone()),
        GlitchCounter::new("вывод", audio.playback().glitches.clone()),
    ]
}

fn report_glitches(counters: &mut [GlitchCounter], after_meter: bool) {
    for counter in counters {
        if let Some(report) = counter.take_report() {
            // Индикатор громкости рисуется без перевода строки — не затираем его.
            if after_meter {
                println!();
            }
            println!("{report}");
        }
    }
}

fn print_devices(audio: &AudioEngine) {
    let (capture, playback) = (audio.capture(), audio.playback());
    println!(
        "Микрофон: {} ({} Гц, каналов: {})",
        capture.device_name, capture.config.sample_rate, capture.config.channels
    );
    println!(
        "Вывод:    {} ({} Гц, каналов: {})",
        playback.device_name, playback.config.sample_rate, playback.config.channels
    );
}

fn clamp_db(level: f32) -> f32 {
    if level.is_finite() { level.clamp(-60.0, 0.0) } else { -60.0 }
}

fn meter_bar(level: f32) -> String {
    let db = clamp_db(level);
    let filled = (((db + 60.0) / 2.0).round() as usize).min(30); // -60..0 dB → 0..30 делений
    format!("{:<30}", "#".repeat(filled))
}

fn print_meter(state: &TxState) {
    let raw = state.level_db();
    let db = clamp_db(raw);
    let bar = meter_bar(raw);
    let status = if state.muted() {
        "[микрофон выключен]"
    } else if state.transmitting() {
        "[ПЕРЕДАЧА]"
    } else {
        "[тишина]"
    };
    print!("\r{db:6.1} dBFS |{bar}| {status:<20}");
    let _ = std::io::stdout().flush();
}

fn print_chat(message: &vwf_proto::ChatMessage) {
    println!("💬 {}: {}", message.name, message.text.replace('\n', "\n   "));
}

const COMMANDS_HELP: &str = "Команды (+ Enter): m — выключить/включить микрофон, \
                             s — задержка джиттер-буфера. Ctrl+C — выход.";

fn handle_command(cmd: &str, audio: &AudioEngine, names: &HashMap<PeerId, String>) {
    match cmd.trim().to_lowercase().as_str() {
        "m" => {
            let state = &audio.tx_state;
            let muted = !state.muted();
            state.set_muted(muted);
            println!(
                "{}",
                if muted {
                    "Микрофон выключен."
                } else {
                    "Микрофон включён."
                }
            );
        }
        "s" => {
            let delays = audio.mixer.delays_ms();
            if delays.is_empty() {
                println!("Пока никого не слышно.");
            }
            for (id, delay) in delays {
                let name = names.get(&id).cloned().unwrap_or_else(|| format!("#{id}"));
                println!("{name}: задержка джиттер-буфера {delay:.0} мс");
            }
        }
        _ => {}
    }
}

/// Читает строки из консоли в отдельном потоке (чтение stdin блокирующее).
fn spawn_stdin_reader() -> tokio_mpsc::UnboundedReceiver<String> {
    let (tx, rx) = tokio_mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// Под каким id в режиме loopback микшер слышит собственный голос.
const LOOPBACK_ID: PeerId = 0;

/// «Плохая сеть» для режима loopback: теряет и задерживает пакеты, чтобы было
/// слышно, как с этим справляются джиттер-буфер, FEC и PLC.
struct SimulatedNetwork {
    queue: mpsc::Sender<(Instant, u32, bytes::Bytes)>,
    loss: f32,
    jitter_ms: u32,
    rng: std::sync::atomic::AtomicU64,
}

impl SimulatedNetwork {
    fn spawn(
        mixer: Arc<std::sync::OnceLock<Arc<Mixer>>>,
        loss_percent: f32,
        jitter_ms: u32,
    ) -> Self {
        let (queue, incoming) = mpsc::channel::<(Instant, u32, bytes::Bytes)>();
        std::thread::spawn(move || {
            let mut in_flight: Vec<(Instant, u32, bytes::Bytes)> = Vec::new();
            loop {
                let next = if let Some(earliest) = in_flight.iter().map(|(due, _, _)| *due).min() {
                    let wait = earliest.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        incoming.try_recv().map_err(|e| match e {
                            mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
                            mpsc::TryRecvError::Disconnected => {
                                mpsc::RecvTimeoutError::Disconnected
                            }
                        })
                    } else {
                        incoming.recv_timeout(wait)
                    }
                } else {
                    incoming.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                };
                match next {
                    Ok(packet) => in_flight.push(packet),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                let now = Instant::now();
                in_flight.retain(|(due, seq, opus)| {
                    if *due <= now {
                        if let Some(mixer) = mixer.get() {
                            mixer.push_packet(LOOPBACK_ID, *seq, opus.clone());
                        }
                        false
                    } else {
                        true
                    }
                });
            }
        });
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        Self {
            queue,
            loss: loss_percent / 100.0,
            jitter_ms,
            rng: std::sync::atomic::AtomicU64::new(seed | 1),
        }
    }

    /// Псевдослучайное число от 0 до 1 (xorshift — для имитации хватает).
    fn random(&self) -> f32 {
        let mut x = self.rng.load(std::sync::atomic::Ordering::Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng.store(x, std::sync::atomic::Ordering::Relaxed);
        (x >> 40) as f32 / (1u64 << 24) as f32
    }

    fn send(&self, seq: u32, opus: &[u8]) {
        if self.random() < self.loss {
            return;
        }
        let delay = Duration::from_millis((self.random() * self.jitter_ms as f32) as u64);
        let _ = self.queue.send((Instant::now() + delay, seq, bytes::Bytes::copy_from_slice(opus)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_clamps_non_finite_and_positive_levels() {
        for level in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 12.0, -30.0] {
            let bar = meter_bar(level);
            assert_eq!(bar.chars().count(), 30, "level={level}: {bar:?}");
        }
    }
}
