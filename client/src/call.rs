//! Всё вместе: звуковые устройства, кодер, микшер и соединение с сервером.
//! Этим пользуются и консольный клиент, и графический.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use vwf_proto::{ChatMessage, ClientMsg, PeerId, PeerInfo, ServerMsg, VideoHeader, VideoKind};

use crate::camera::CameraSharer;

use crate::audio::{self, Wakeup};
use crate::cues::Cue;
use crate::jitter::Delay;
use crate::net;
use ringbuf::{HeapCons, HeapProd};

use crate::pipeline::{Mixer, MixerOutput, Transmitter, TxSettings, TxState};
use crate::screen::{ShareSettings, Sharer};

/// Параметры звука.
#[derive(Clone, Debug)]
pub struct AudioSettings {
    /// Микрофон (часть имени); `None` — системный по умолчанию.
    pub input: Option<String>,
    /// Устройство вывода (часть имени); `None` — системное по умолчанию.
    pub output: Option<String>,
    pub tx: TxSettings,
    pub jitter: Delay,
    /// Сколько звука держать готовым для звуковой карты, мс.
    pub playback_ms: u32,
    /// Звуки событий: кто-то вошёл или вышел, выключен микрофон и т.п.
    pub cues: bool,
    /// Выключить звук входящих голосов до запуска вывода.
    pub deafened: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
            tx: TxSettings::default(),
            jitter: Delay::default(),
            // 20 мс хватает, пока процессор свободен; 30 — запас на случай,
            // если поток микшера проснётся с опозданием (нагрузка, демонстрация).
            playback_ms: 30,
            cues: true,
            deafened: false,
        }
    }
}

/// Куда кодер отдаёт готовые пакеты: `(seq, opus)`.
type SendVoice = Arc<dyn Fn(u32, &[u8]) + Send + Sync>;

/// Микрофон и кодер.
struct Input {
    // Порядок полей важен: сначала останавливаем поток, потом устройство.
    tx: Transmitter,
    capture: audio::Capture,
}

/// Динамики и поток микшера.
struct Output {
    thread: MixerOutput,
    playback: audio::Playback,
}

/// Запущенные микрофон, динамики, микшер и кодер. Устройства можно менять
/// на ходу ([`AudioEngine::set_input`], [`AudioEngine::set_output`]):
/// звонок при этом не прерывается, а микшер сохраняет громкости и буферы.
pub struct AudioEngine {
    pub mixer: Arc<Mixer>,
    pub tx_state: Arc<TxState>,
    settings: AudioSettings,
    send: SendVoice,
    input: Input,
    output: Output,
}

impl AudioEngine {
    /// Открывает устройства и запускает кодер; `send(seq, opus)` получает пакеты.
    pub fn start(
        settings: &AudioSettings,
        tx_state: Arc<TxState>,
        send: impl Fn(u32, &[u8]) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let mixer = Arc::new(Mixer::new(settings.jitter));
        mixer.set_deafened(settings.deafened);
        mixer.set_cues_enabled(settings.cues);
        mixer.attach_tx(tx_state.clone());
        let output = start_output(&mixer, settings, settings.output.as_deref())?;
        let send: SendVoice = Arc::new(send);
        let input = start_input(&tx_state, settings, &send, settings.input.as_deref(), 0)?;
        Ok(Self { mixer, tx_state, settings: settings.clone(), send, input, output })
    }

    /// Открытый микрофон.
    pub fn capture(&self) -> &audio::Capture {
        &self.input.capture
    }

    /// Открытое устройство вывода.
    pub fn playback(&self) -> &audio::Playback {
        &self.output.playback
    }

    /// Переключает микрофон (часть имени; `None` — системный по умолчанию).
    /// Если новое устройство не открылось, остаётся старое.
    pub fn set_input(&mut self, device: Option<&str>) -> anyhow::Result<()> {
        // Новое устройство открываем, пока старое ещё работает: так ошибка
        // ничего не ломает, а пауза в передаче — только на перезапуск кодера.
        let (capture, mic, wakeup) = open_input(device)?;
        let encoder = Transmitter::build_encoder(&self.settings.tx)?;
        // Номер кадра — время записи (см. `Transmitter::spawn`), поэтому новый
        // кодер продолжает нумерацию старого, а не начинает с нуля.
        let next_seq = self.input.tx.stop();
        let tx = spawn_tx_with_encoder(&self.tx_state, &self.send, mic, wakeup, next_seq, encoder)?;
        self.input = Input { tx, capture };
        self.settings.input = device.map(str::to_string);
        Ok(())
    }

    /// Переключает устройство вывода (часть имени; `None` — системное по
    /// умолчанию). Если новое устройство не открылось, остаётся старое.
    pub fn set_output(&mut self, device: Option<&str>) -> anyhow::Result<()> {
        let (playback, speakers, wakeup) = open_output(device)?;
        // Два потока микшера не должны забирать кадры одновременно.
        self.output.thread.stop();
        let thread = self.mixer.spawn_output_with_rate(
            speakers,
            playback.sample_rate.clone(),
            wakeup,
            self.settings.playback_ms.clamp(5, 200),
        )?;
        self.output = Output { thread, playback };
        self.settings.output = device.map(str::to_string);
        Ok(())
    }
}

fn open_input(
    device: Option<&str>,
) -> anyhow::Result<(audio::Capture, HeapCons<f32>, Arc<Wakeup>)> {
    let wakeup = Arc::new(Wakeup::default());
    let (capture, mic) = audio::start_capture(device, wakeup.clone())?;
    Ok((capture, mic, wakeup))
}

fn open_output(
    device: Option<&str>,
) -> anyhow::Result<(audio::Playback, HeapProd<f32>, Arc<Wakeup>)> {
    let wakeup = Arc::new(Wakeup::default());
    let (playback, speakers) = audio::start_playback(device, wakeup.clone())?;
    Ok((playback, speakers, wakeup))
}

fn spawn_tx_with_encoder(
    tx_state: &Arc<TxState>,
    send: &SendVoice,
    mic: HeapCons<f32>,
    wakeup: Arc<Wakeup>,
    first_seq: u32,
    encoder: opus::Encoder,
) -> anyhow::Result<Transmitter> {
    let send = send.clone();
    Transmitter::spawn_with_encoder(
        mic,
        wakeup,
        tx_state.clone(),
        encoder,
        first_seq,
        move |seq, opus| send(seq, opus),
    )
}

fn start_input(
    tx_state: &Arc<TxState>,
    settings: &AudioSettings,
    send: &SendVoice,
    device: Option<&str>,
    first_seq: u32,
) -> anyhow::Result<Input> {
    let (capture, mic, wakeup) = open_input(device)?;
    let encoder = Transmitter::build_encoder(&settings.tx)?;
    let tx = spawn_tx_with_encoder(tx_state, send, mic, wakeup, first_seq, encoder)?;
    Ok(Input { tx, capture })
}

fn start_output(
    mixer: &Arc<Mixer>,
    settings: &AudioSettings,
    device: Option<&str>,
) -> anyhow::Result<Output> {
    let (playback, speakers, wakeup) = open_output(device)?;
    let thread = mixer.spawn_output_with_rate(
        speakers,
        playback.sample_rate.clone(),
        wakeup,
        settings.playback_ms.clamp(5, 200),
    )?;
    Ok(Output { thread, playback })
}

/// Что происходит в комнате.
#[derive(Debug, Clone)]
pub enum CallEvent {
    PeerJoined(PeerInfo),
    PeerLeft(PeerId),
    /// Изменился статус участника или наш собственный (`id` совпадает с `Call::me`).
    PeerUpdated(PeerInfo),
    /// Новое сообщение в чате (в том числе наше собственное, вернувшееся от сервера).
    Chat(ChatMessage),
    /// Кадр (H.264) экрана, который мы смотрим. Декодировать его — дело
    /// окна просмотра (или [`crate::screen::Viewer`]).
    ScreenPacket {
        from: PeerId,
        header: VideoHeader,
        data: Vec<u8>,
    },
    /// Сколько человек смотрит наш экран.
    Viewers(u32),
    /// Наша демонстрация прервалась сама (например, закрыли показываемое окно).
    ShareStopped(String),
    /// Кадр (H.264) камеры, которую мы смотрим, — или своей (`from` == наш
    /// id): превью в своей плитке, слой 0, мимо сети.
    CameraPacket {
        from: PeerId,
        header: VideoHeader,
        data: Vec<u8>,
    },
    /// Сколько зрителей у каждого слоя нашей камеры.
    CameraViewers([u32; vwf_proto::CAMERA_LAYERS]),
    /// Наша камера отключилась сама (например, её выдернули).
    CameraStopped(String),
    /// Аватарка участника: тип картинки и данные. `None` — убрал аватарку
    /// (или прислал не картинку).
    Avatar {
        id: PeerId,
        image: Option<(&'static str, Vec<u8>)>,
    },
    /// Соединение закрылось не по нашей инициативе.
    Ended {
        reason: String,
        /// Связь потерялась (а не сервер нас отключил или остановился):
        /// имеет смысл переподключиться.
        lost: bool,
    },
}

/// Состояние комнаты, которое обновляет задача управляющего канала.
struct Room {
    me: PeerInfo,
    peers: HashMap<PeerId, PeerInfo>,
    /// Сообщения чата: история с сервера и всё, что пришло после.
    chat: VecDeque<ChatMessage>,
}

/// Сколько сообщений чата держать в памяти.
const CHAT_KEEP: usize = 500;

/// Захват может завершиться ещё до возврата start. Номер запуска привязывает
/// сообщение об ошибке к конкретной камере или демонстрации.
struct Publication<T> {
    slot: Mutex<PublicationState<T>>,
}

struct PublicationState<T> {
    generation: u64,
    active: Option<T>,
}

impl<T> Default for Publication<T> {
    fn default() -> Self {
        Self { slot: Mutex::new(PublicationState { generation: 0, active: None }) }
    }
}

impl<T> Publication<T> {
    fn start(
        &self,
        open: impl FnOnce(u64) -> anyhow::Result<T>,
        announce: impl Fn(bool),
    ) -> anyhow::Result<()> {
        let generation = self.stop(None, || announce(false)).expect("без условия");
        let source = open(generation)?;
        let mut slot = self.slot.lock().unwrap();
        if slot.generation != generation {
            drop(slot);
            drop(source);
            anyhow::bail!("запуск отменён");
        }
        slot.active = Some(source);
        announce(true);
        Ok(())
    }

    fn stop(&self, expected: Option<u64>, announce: impl FnOnce()) -> Option<u64> {
        let mut slot = self.slot.lock().unwrap();
        if expected.is_some_and(|g| g != slot.generation || slot.active.is_none()) {
            return None;
        }
        slot.generation = slot.generation.wrapping_add(1);
        let generation = slot.generation;
        let source = slot.active.take();
        if source.is_some() {
            announce();
        }
        // Поток захвата может в этот момент ждать тот же замок в обработчике ошибки.
        drop(slot);
        drop(source);
        Some(generation)
    }
}

struct CallTasks {
    closer: net::Closer,
    hanging_up: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl CallTasks {
    fn stop(&mut self) {
        if self.hanging_up.swap(true, Ordering::SeqCst) {
            return;
        }
        self.closer.close_now();
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

impl Drop for CallTasks {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Room {
    fn push_voice(&self, mixer: &Mixer, from: PeerId, seq: u32, opus: Bytes) {
        if from == self.me.id || self.peers.contains_key(&from) {
            mixer.push_packet(from, seq, opus);
        }
    }
}

/// Активный звонок.
pub struct Call {
    pub my_id: PeerId,
    /// Отпечаток сертификата сервера.
    pub fingerprint: String,
    pub audio: AudioEngine,
    room: Arc<Mutex<Room>>,
    control: net::Control,
    network: CallTasks,
    start_events: Option<tokio::sync::oneshot::Sender<()>>,
    on_event: OnEvent,
    video: net::VideoSender,
    /// Наша демонстрация экрана, если идёт.
    sharer: Arc<Publication<Sharer>>,
    /// Чьи экраны мы смотрим.
    watching: Arc<Mutex<HashSet<PeerId>>>,
    camera_video: net::VideoSender,
    /// Наша камера, если включена.
    camera: Arc<Publication<CameraSharer>>,
    /// Чьи камеры мы смотрим и в каком слое.
    camera_watching: Arc<Mutex<HashMap<PeerId, u8>>>,
}

type OnEvent = Arc<dyn Fn(CallEvent) + Send + Sync>;

/// Лёгкая ручка для запуска и остановки камеры/экрана вне блокировки `Call`.
#[derive(Clone)]
pub struct CallMedia {
    my_id: PeerId,
    control: net::Control,
    on_event: OnEvent,
    video: net::VideoSender,
    sharer: Arc<Publication<Sharer>>,
    camera_video: net::VideoSender,
    camera: Arc<Publication<CameraSharer>>,
    hanging_up: Arc<AtomicBool>,
}

impl CallMedia {
    pub fn start_share(&self, source: &str, settings: ShareSettings) -> anyhow::Result<()> {
        anyhow::ensure!(!self.hanging_up.load(Ordering::Acquire), "звонок завершён");
        let video = self.video.clone();
        let control = self.control.clone();
        let on_event = self.on_event.clone();
        let owner = Arc::downgrade(&self.sharer);
        self.sharer.start(
            move |generation| {
                Sharer::start(
                    source,
                    settings,
                    move |frame| video.send(frame),
                    move |reason| {
                        if let Some(owner) = owner.upgrade()
                            && owner
                                .stop(Some(generation), || {
                                    control.send(ClientMsg::SetSharing { sharing: false })
                                })
                                .is_some()
                        {
                            on_event(CallEvent::ShareStopped(reason));
                        }
                    },
                )
            },
            |sharing| self.control.send(ClientMsg::SetSharing { sharing }),
        )?;
        if self.hanging_up.load(Ordering::Acquire) {
            self.sharer.stop(None, || {});
            anyhow::bail!("звонок завершён");
        }
        Ok(())
    }

    pub fn stop_share(&self) {
        let control = &self.control;
        let active = !self.hanging_up.load(Ordering::Acquire);
        self.sharer.stop(None, || {
            if active {
                control.send(ClientMsg::SetSharing { sharing: false });
            }
        });
    }

    pub fn start_camera(&self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(!self.hanging_up.load(Ordering::Acquire), "звонок завершён");
        let layers = crate::camera::platform_layers();
        let video = self.camera_video.clone();
        let control = self.control.clone();
        let on_event = self.on_event.clone();
        let preview_event = self.on_event.clone();
        let owner = Arc::downgrade(&self.camera);
        let me = self.my_id;
        self.camera.start(
            move |generation| {
                CameraSharer::start(
                    id,
                    layers,
                    move |frame| video.send(frame),
                    move |frame| {
                        preview_event(CallEvent::CameraPacket {
                            from: me,
                            header: frame.header,
                            data: frame.data,
                        })
                    },
                    move |reason| {
                        if let Some(owner) = owner.upgrade()
                            && owner
                                .stop(Some(generation), || {
                                    control.send(ClientMsg::SetCamera { layers: 0 })
                                })
                                .is_some()
                        {
                            on_event(CallEvent::CameraStopped(reason));
                        }
                    },
                )
            },
            |on| self.control.send(ClientMsg::SetCamera { layers: if on { layers } else { 0 } }),
        )?;
        if self.hanging_up.load(Ordering::Acquire) {
            self.camera.stop(None, || {});
            anyhow::bail!("звонок завершён");
        }
        Ok(())
    }

    pub fn stop_camera(&self) {
        let control = &self.control;
        let active = !self.hanging_up.load(Ordering::Acquire);
        self.camera.stop(None, || {
            if active {
                control.send(ClientMsg::SetCamera { layers: 0 });
            }
        });
    }
}

/// Просит у показывающего опорный кадр: картинка сломалась (потерялся кадр)
/// или окно просмотра только открылось. Дёшево клонируется.
#[derive(Clone)]
pub struct KeyframeRequester(net::Control);

impl KeyframeRequester {
    pub fn request(&self, id: PeerId) {
        self.0.send(ClientMsg::RequestKeyframe { id });
    }

    /// То же для камеры `id`: опорный кадр слоя, который нам сейчас пересылают.
    pub fn request_camera(&self, id: PeerId) {
        self.0.send(ClientMsg::RequestCameraKeyframe { id });
    }
}

impl Call {
    /// Подключается к серверу и запускает звук. События комнаты передаются в `on_event`.
    /// `credentials` — секрет хоста, если мы им являемся, и пароль комнаты;
    /// `trust` — как проверять сертификат сервера.
    pub async fn start(
        server: &str,
        name: &str,
        credentials: net::Credentials<'_>,
        trust: net::Trust<'_>,
        settings: &AudioSettings,
        tx_state: Arc<TxState>,
        on_event: impl Fn(CallEvent) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let mut call =
            Self::start_paused(server, name, credentials, trust, settings, tx_state, on_event)
                .await?;
        call.begin_events();
        Ok(call)
    }

    /// Даёт интерфейсу установить начальный снимок комнаты до обработки новых событий.
    pub async fn start_paused(
        server: &str,
        name: &str,
        credentials: net::Credentials<'_>,
        trust: net::Trust<'_>,
        settings: &AudioSettings,
        tx_state: Arc<TxState>,
        on_event: impl Fn(CallEvent) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let on_event: OnEvent = Arc::new(on_event);
        let mut session = net::connect_as(server, name, credentials, trust).await?;
        let my_id = session.me.id;
        let fingerprint = session.fingerprint.clone();
        let skip = session.chat.len().saturating_sub(CHAT_KEEP);
        let room = Arc::new(Mutex::new(Room {
            me: session.me.clone(),
            peers: session.peers.iter().map(|p| (p.id, p.clone())).collect(),
            chat: session.chat.iter().skip(skip).cloned().collect(),
        }));

        let sender = session.voice_sender();
        let audio =
            AudioEngine::start(settings, tx_state, move |seq, opus| sender.send(seq, opus))?;

        let receiver = session.voice_receiver();
        let rx_mixer = audio.mixer.clone();
        let voice_room = room.clone();
        let voice_task = tokio::spawn(async move {
            while let Some((from, seq, opus)) = receiver.recv().await {
                voice_room.lock().unwrap().push_voice(&rx_mixer, from, seq, opus);
            }
        });

        let control = session.control();
        let closer = session.closer();
        let hanging_up = Arc::new(AtomicBool::new(false));

        // Демонстрация экрана: свои кадры — в сеть, чужие — в декодер.
        let video = session.video_sender();
        let sharer: Arc<Publication<Sharer>> = Arc::default();
        let watching: Arc<Mutex<HashSet<PeerId>>> = Arc::default();
        // Камера: свои слои — в сеть, чужие — в окно.
        let camera_video = session.camera_sender();
        let camera: Arc<Publication<CameraSharer>> = Arc::default();
        let camera_watching: Arc<Mutex<HashMap<PeerId, u8>>> = Arc::default();
        let video_task = {
            let receiver = session.video_receiver();
            let watching = watching.clone();
            let camera_watching = camera_watching.clone();
            let on_event = on_event.clone();
            tokio::spawn(async move {
                while let Some((from, header, data)) = receiver.recv().await {
                    let event = match header.kind {
                        VideoKind::Screen if watching.lock().unwrap().contains(&from) => {
                            CallEvent::ScreenPacket { from, header, data }
                        }
                        VideoKind::Camera
                            if camera_watching.lock().unwrap().contains_key(&from) =>
                        {
                            CallEvent::CameraPacket { from, header, data }
                        }
                        _ => continue,
                    };
                    on_event(event);
                }
            })
        };
        let (start_events, ready) = tokio::sync::oneshot::channel();
        let control_task = {
            let on_event = on_event.clone();
            let sharer = sharer.clone();
            let camera = camera.clone();
            let watching = watching.clone();
            let camera_watching = camera_watching.clone();
            let stop_watching = move |id: PeerId| {
                watching.lock().unwrap().remove(&id);
            };
            let stop_watching_camera = move |id: PeerId| {
                camera_watching.lock().unwrap().remove(&id);
            };
            let mixer = audio.mixer.clone();
            let room = room.clone();
            let hanging_up = hanging_up.clone();
            let closer = closer.clone();
            tokio::spawn(async move {
                if ready.await.is_err() {
                    return;
                }
                let reason = loop {
                    match session.next_event().await {
                        Ok(Some(ServerMsg::PeerJoined(peer))) => {
                            mixer.play_cue(Cue::PeerJoined);
                            room.lock().unwrap().peers.insert(peer.id, peer.clone());
                            on_event(CallEvent::PeerJoined(peer));
                        }
                        Ok(Some(ServerMsg::PeerLeft { id })) => {
                            room.lock().unwrap().peers.remove(&id);
                            mixer.remove_speaker(id);
                            stop_watching(id);
                            stop_watching_camera(id);
                            mixer.play_cue(Cue::PeerLeft);
                            on_event(CallEvent::PeerLeft(id));
                        }
                        Ok(Some(ServerMsg::Chat(message))) => {
                            if message.from != my_id {
                                mixer.play_cue(Cue::Message);
                            }
                            {
                                let mut room = room.lock().unwrap();
                                while room.chat.len() >= CHAT_KEEP {
                                    room.chat.pop_front();
                                }
                                room.chat.push_back(message.clone());
                            }
                            on_event(CallEvent::Chat(message));
                        }
                        Ok(Some(ServerMsg::Avatar { id, data })) => {
                            let image = image_type(&data).map(|mime| (mime, data));
                            on_event(CallEvent::Avatar { id, image });
                        }
                        Ok(Some(ServerMsg::KeyframeNeeded)) => {
                            if let Some(sharer) = sharer.slot.lock().unwrap().active.as_ref() {
                                sharer.request_keyframe();
                            }
                        }
                        Ok(Some(ServerMsg::Viewers { count })) => {
                            if let Some(sharer) = sharer.slot.lock().unwrap().active.as_ref() {
                                sharer.set_viewers(count);
                            }
                            on_event(CallEvent::Viewers(count));
                        }
                        Ok(Some(ServerMsg::CameraKeyframeNeeded { layer })) => {
                            if let Some(camera) = camera.slot.lock().unwrap().active.as_ref() {
                                camera.request_keyframe(layer);
                            }
                        }
                        Ok(Some(ServerMsg::CameraViewers { layers })) => {
                            if let Some(camera) = camera.slot.lock().unwrap().active.as_ref() {
                                camera.set_viewers(layers);
                            }
                            on_event(CallEvent::CameraViewers(layers));
                        }
                        Ok(Some(ServerMsg::PeerUpdated(peer))) => {
                            if !peer.sharing {
                                stop_watching(peer.id);
                            }
                            if !peer.camera {
                                stop_watching_camera(peer.id);
                            }
                            {
                                let mut room = room.lock().unwrap();
                                if peer.id == my_id {
                                    room.me = peer.clone();
                                } else {
                                    room.peers.insert(peer.id, peer.clone());
                                }
                            }
                            on_event(CallEvent::PeerUpdated(peer));
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break "сервер закрыл соединение".to_string(),
                        Err(e) => break format!("соединение потеряно: {e:#}"),
                    }
                };
                // Если сервер сам назвал причину (например, «сервер остановлен»),
                // она понятнее технического текста ошибки.
                let lost = !closer.closed_by_server();
                let reason = closer.close_reason().unwrap_or(reason);
                if !hanging_up.load(Ordering::Acquire) {
                    on_event(CallEvent::Ended { reason, lost });
                }
            })
        };

        Ok(Self {
            my_id,
            fingerprint,
            audio,
            room,
            control,
            network: CallTasks {
                closer,
                hanging_up,
                tasks: vec![voice_task, control_task, video_task],
            },
            start_events: Some(start_events),
            on_event,
            video,
            sharer,
            watching,
            camera_video,
            camera,
            camera_watching,
        })
    }

    /// Вызывающий уже установил снимок; сообщения после Welcome ждут в том же потоке QUIC.
    pub fn begin_events(&mut self) {
        if let Some(ready) = self.start_events.take() {
            self.sync_status();
            self.audio.mixer.play_cue(Cue::Connected);
            let _ = ready.send(());
        }
    }

    /// Мы сами, как нас видит сервер.
    pub fn me(&self) -> PeerInfo {
        self.room.lock().unwrap().me.clone()
    }

    /// Кто сейчас в комнате (кроме нас).
    pub fn peers(&self) -> Vec<PeerInfo> {
        let mut peers: Vec<PeerInfo> = self.room.lock().unwrap().peers.values().cloned().collect();
        peers.sort_by_key(|p| p.id);
        peers
    }

    /// Сообщения чата, старые — первыми.
    pub fn chat(&self) -> Vec<ChatMessage> {
        self.room.lock().unwrap().chat.iter().cloned().collect()
    }

    /// Отправляет сообщение в чат. Оно придёт обратно событием
    /// [`CallEvent::Chat`], когда сервер разошлёт его всем.
    /// Своя аватарка для остальных (пустая — убрать). Картинка должна быть
    /// JPEG, PNG или WebP не больше [`vwf_proto::MAX_AVATAR_BYTES`].
    pub fn set_avatar(&self, data: Vec<u8>) {
        if data.is_empty() || image_type(&data).is_some() {
            self.control.send(ClientMsg::SetAvatar { data });
        }
    }

    pub fn send_chat(&self, text: &str) {
        let text: String = text.trim().chars().take(vwf_proto::MAX_CHAT_CHARS).collect();
        if !text.is_empty() {
            self.control.send(ClientMsg::Chat { text });
        }
    }

    pub fn mixer(&self) -> &Arc<Mixer> {
        &self.audio.mixer
    }

    /// Переключает микрофон, не прерывая звонок.
    pub fn set_input(&mut self, device: Option<&str>) -> anyhow::Result<()> {
        self.audio.set_input(device)
    }

    /// Переключает динамики или наушники, не прерывая звонок.
    pub fn set_output(&mut self, device: Option<&str>) -> anyhow::Result<()> {
        self.audio.set_output(device)
    }

    /// Сообщает остальным, выключены ли у нас микрофон и звук.
    /// Вызывать после каждого их переключения.
    pub fn sync_status(&self) {
        self.control.send(ClientMsg::SetStatus {
            muted: self.audio.tx_state.muted(),
            deafened: self.audio.mixer.deafened(),
        });
    }

    /// Только для хоста: заглушить участника для всех (или вернуть ему голос).
    pub fn set_server_mute(&self, id: PeerId, muted: bool) {
        self.control.send(ClientMsg::SetServerMute { id, muted });
    }

    /// Только для хоста: отключить участника от комнаты.
    pub fn kick(&self, id: PeerId) {
        self.control.send(ClientMsg::Kick { id });
    }

    /// Клонируемая ручка для блокирующих операций камеры и демонстрации экрана.
    pub fn media(&self) -> CallMedia {
        CallMedia {
            my_id: self.my_id,
            control: self.control.clone(),
            on_event: self.on_event.clone(),
            video: self.video.clone(),
            sharer: self.sharer.clone(),
            camera_video: self.camera_video.clone(),
            camera: self.camera.clone(),
            hanging_up: self.network.hanging_up.clone(),
        }
    }

    /// Начинает показывать экран: `source` — идентификатор из
    /// [`crate::screen::sources`]. Предыдущая демонстрация, если была, заканчивается.
    pub fn start_share(&self, source: &str, settings: ShareSettings) -> anyhow::Result<()> {
        self.media().start_share(source, settings)
    }

    /// Заканчивает показ экрана.
    pub fn stop_share(&self) {
        self.media().stop_share();
    }

    /// Идёт ли наша демонстрация.
    pub fn sharing(&self) -> bool {
        self.sharer.slot.lock().unwrap().active.is_some()
    }

    /// Смотреть экран участника `id` (или перестать). Кадры приходят
    /// событиями [`CallEvent::ScreenPacket`].
    pub fn watch(&self, id: PeerId, watch: bool) {
        let changed = if watch {
            self.watching.lock().unwrap().insert(id)
        } else {
            self.watching.lock().unwrap().remove(&id)
        };
        if changed {
            self.control.send(ClientMsg::Watch { id, watch });
        }
    }

    /// Кто может попросить у показывающего опорный кадр (из любого потока).
    pub fn keyframe_requester(&self) -> KeyframeRequester {
        KeyframeRequester(self.control.clone())
    }

    /// Включает камеру `id` (из [`crate::camera::cameras`]). Предыдущая,
    /// если была, выключается. Своё превью приходит событиями
    /// [`CallEvent::CameraPacket`] с нашим id.
    pub fn start_camera(&self, id: &str) -> anyhow::Result<()> {
        self.media().start_camera(id)
    }

    /// Выключает камеру.
    pub fn stop_camera(&self) {
        self.media().stop_camera();
    }

    /// Включена ли наша камера.
    pub fn camera_on(&self) -> bool {
        self.camera.slot.lock().unwrap().active.is_some()
    }

    /// Своё превью открылось заново — нужен опорный кадр слоя 0.
    pub fn camera_preview_keyframe(&self) {
        if let Some(camera) = self.camera.slot.lock().unwrap().active.as_ref() {
            camera.request_keyframe(0);
        }
    }

    /// Смотреть камеру участника `id` в слое `layer` (0 — для маленькой
    /// плитки, [`vwf_proto::CAMERA_LAYERS`]` - 1` — на весь экран); `None` —
    /// перестать. Кадры приходят событиями [`CallEvent::CameraPacket`].
    pub fn watch_camera(&self, id: PeerId, layer: Option<u8>) {
        if id == self.my_id {
            return;
        }
        let layer = layer.map(|l| l.min(vwf_proto::CAMERA_LAYERS as u8 - 1));
        let changed = {
            let mut watching = self.camera_watching.lock().unwrap();
            match layer {
                Some(layer) => watching.insert(id, layer) != Some(layer),
                None => watching.remove(&id).is_some(),
            }
        };
        if changed {
            self.control.send(ClientMsg::WatchCamera { id, layer });
        }
    }

    /// Завершает звонок.
    pub async fn hang_up(mut self) {
        self.stop();
        self.network.closer.close().await;
    }

    fn stop(&mut self) {
        self.network.stop();
        // Соединение уже закрыто; сообщать серверу об остановке источников не требуется.
        self.sharer.stop(None, || {});
        self.camera.stop(None, || {});
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.stop();
    }
}

// Звонок хранится в общем состоянии графического приложения и переходит между
// потоками, поэтому он обязан быть `Send`. Проверяем это при компиляции.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Call>();
};

/// Тип картинки по первым байтам: аватарки показываются только если это
/// действительно JPEG, PNG или WebP разумного размера.
pub fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.len() > vwf_proto::MAX_AVATAR_BYTES {
        return None;
    }
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn dropping_call_tasks_closes_connection_without_ended() {
        let server = vwf_server::Server::bind(vwf_server::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            echo: false,
            data_dir: None,
            name: "Тест".into(),
            discovery: None,
            admin_token: None,
        })
        .unwrap();
        let addr = server.local_addr().unwrap().to_string();
        tokio::spawn(server.run());
        let mut session = net::connect(&addr, "Тест").await.unwrap();
        let closer = session.closer();
        let hanging_up = Arc::new(AtomicBool::new(false));
        let ending = hanging_up.clone();
        let (ended, observed) = tokio::sync::oneshot::channel();
        let reader = tokio::spawn(async move {
            while let Ok(Some(_)) = session.next_event().await {}
            if !ending.load(Ordering::SeqCst) {
                let _ = ended.send(());
            }
        });
        drop(CallTasks { closer: closer.clone(), hanging_up, tasks: vec![reader] });
        assert!(timeout(Duration::from_secs(2), observed).await.unwrap().is_err());
        assert!(closer.close_reason().is_some());
    }

    #[test]
    fn departed_peer_cannot_recreate_speaker() {
        let me = PeerInfo::new(1, "Хост");
        let peer = PeerInfo::new(2, "Гость");
        let mut room =
            Room { me, peers: HashMap::from([(peer.id, peer.clone())]), chat: VecDeque::new() };
        let mixer = Mixer::new(Delay::default());
        room.push_voice(&mixer, peer.id, 1, Bytes::from_static(&[1]));
        assert_eq!(mixer.stats().len(), 1);
        room.peers.remove(&peer.id);
        mixer.remove_speaker(peer.id);
        room.push_voice(&mixer, peer.id, 2, Bytes::from_static(&[1]));
        assert!(mixer.stats().is_empty());
        room.push_voice(&mixer, room.me.id, 3, Bytes::from_static(&[1]));
        assert_eq!(mixer.stats().len(), 1);
    }

    #[test]
    fn stale_capture_error_cannot_stop_replacement() {
        let publication = Publication::default();
        let events = Mutex::new(Vec::new());
        let announce = |on| events.lock().unwrap().push(on);
        publication.start(Ok, announce).unwrap();
        let old = publication.slot.lock().unwrap().active.unwrap();
        publication.start(Ok, announce).unwrap();
        assert!(publication.stop(Some(old), || announce(false)).is_none());
        let current = publication.slot.lock().unwrap().active.unwrap();
        assert!(publication.stop(Some(current), || announce(false)).is_some());
        assert!(publication.slot.lock().unwrap().active.is_none());
        assert_eq!(*events.lock().unwrap(), [true, false, true, false]);
    }
}

#[cfg(test)]
mod avatar_tests {
    use super::image_type;

    #[test]
    fn only_real_images_are_avatars() {
        assert_eq!(image_type(&[0xFF, 0xD8, 0xFF, 0xE0, 1, 2]), Some("image/jpeg"));
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(image_type(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_type(b"<svg onload=alert(1)>"), None);
        assert_eq!(image_type(&[]), None);
        let huge = [&[0xFF, 0xD8, 0xFF][..], &vec![0; vwf_proto::MAX_AVATAR_BYTES]].concat();
        assert_eq!(image_type(&huge), None);
    }
}
