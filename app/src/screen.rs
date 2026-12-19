//! Демонстрация экрана в окне программы.
//!
//! Чужой экран открывается в отдельном окне (`screen-<id>`, страница
//! `ui/viewer.html`): его удобно растянуть или унести на второй монитор.
//! На телефоне отдельных окон нет: там экран показывает слой поверх
//! комнаты в главном окне (`ui/app.js`), кадры те же.
//!
//! Кадры (H.264) окно получает двумя путями:
//! - **напрямую** — через канал Tauri, и декодирует их само видеокартой
//!   (WebCodecs в WebView2). Быстро и почти без нагрузки на процессор;
//! - **через JPEG**, если декодера в окне нет или он не справился: тогда
//!   кадры декодирует [`vwf_client::screen::Viewer`] в JPEG, окно узнаёт о
//!   новом кадре событием `screen-frame` и загружает картинку по адресу
//!   `screen://localhost/<id>/<номер>`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::http::{Request, Response, StatusCode};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, Manager, State};
#[cfg(desktop)]
use tauri::{WebviewUrl, WebviewWindowBuilder};
use vwf_client::call::KeyframeRequester;
use vwf_client::screen::{ShareSettings, Viewer, ViewerFrame};
use vwf_proto::{PeerId, VideoHeader};

use crate::{AppState, CmdResult};

/// Куда отдавать кадры экрана участника.
enum Sink {
    /// Окно декодирует само: кадры как есть, `[заголовок][H.264]`.
    Direct(Channel<InvokeResponseBody>),
    /// Окно показывает JPEG.
    Jpeg,
}

/// Всё о просмотре чужих экранов.
#[derive(Default)]
pub struct Screens {
    sinks: Mutex<HashMap<PeerId, (u64, Sink)>>,
    /// Монотонный номер подписки (защита от позднего закрытия старого окна).
    next_token: AtomicU64,
    /// Последний JPEG-кадр каждого, кого смотрим через JPEG.
    frames: Mutex<HashMap<PeerId, Arc<Vec<u8>>>>,
    /// Номер кадра для адреса картинки: каждый адрес новый, и окно не берёт
    /// старый кадр из кэша.
    counter: AtomicU64,
    /// Декодер в JPEG; запускается, только если он кому-то нужен.
    jpeg: Mutex<Option<Viewer>>,
    /// Как попросить опорный кадр у показывающего (у текущего звонка).
    requests: Arc<KeyframeRequests>,
}

fn drop_viewer_in_background(viewer: Option<Viewer>) {
    let Some(viewer) = viewer else { return };
    #[cfg(not(test))]
    {
        tauri::async_runtime::spawn_blocking(move || drop(viewer));
    }
    #[cfg(test)]
    {
        drop(viewer);
    }
}

type SendKeyframeRequest = Box<dyn Fn(PeerId) + Send + Sync>;

#[derive(Default)]
struct KeyframeRequests {
    generation: AtomicU64,
    send: Mutex<Option<SendKeyframeRequest>>,
}

impl Screens {
    fn generation(&self) -> u64 {
        self.requests.generation.load(Ordering::Relaxed)
    }

    fn set_requester(&self, send: impl Fn(PeerId) + Send + Sync + 'static) {
        *self.requests.send.lock().unwrap() = Some(Box::new(send));
    }

    pub(crate) fn request_keyframe(&self, id: PeerId) {
        if let Some(send) = self.requests.send.lock().unwrap().as_ref() {
            send(id);
        }
    }

    #[cfg(mobile)]
    pub(crate) fn active_peers(&self) -> Vec<PeerId> {
        self.sinks.lock().unwrap().keys().copied().collect()
    }

    fn has_sink(&self, id: PeerId) -> bool {
        self.sinks.lock().unwrap().contains_key(&id)
    }

    fn allocate_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn subscribe(&self, id: PeerId, sink: Sink, token: u64) -> bool {
        self.next_token.fetch_max(token, Ordering::Relaxed);
        let unused = {
            let mut jpeg = self.jpeg.lock().unwrap();
            let mut sinks = self.sinks.lock().unwrap();
            if sinks.get(&id).is_some_and(|(current, _)| *current > token) {
                return false;
            }
            sinks.insert(id, (token, sink));
            if !sinks.values().any(|(_, s)| matches!(s, Sink::Jpeg)) { jpeg.take() } else { None }
        };
        drop_viewer_in_background(unused);
        true
    }

    fn unsubscribe(&self, id: PeerId, token: u64) -> bool {
        let (removed, unused) = {
            let mut jpeg = self.jpeg.lock().unwrap();
            let mut sinks = self.sinks.lock().unwrap();
            if !sinks.get(&id).is_some_and(|(current, _)| *current == token) {
                return false;
            }
            sinks.remove(&id);
            self.frames.lock().unwrap().remove(&id);
            if let Some(viewer) = jpeg.as_ref() {
                viewer.forget(id);
            }
            let unused = if !sinks.values().any(|(_, s)| matches!(s, Sink::Jpeg)) {
                jpeg.take()
            } else {
                None
            };
            (true, unused)
        };
        drop_viewer_in_background(unused);
        removed
    }

    fn jpeg_requester(&self, generation: u64) -> impl Fn(PeerId) + Send + 'static + use<> {
        let requests = self.requests.clone();
        move |id| {
            let current = requests.send.lock().unwrap();
            if requests.generation.load(Ordering::Relaxed) == generation
                && let Some(send) = current.as_ref()
            {
                send(id);
            }
        }
    }

    fn forget(&self, id: PeerId) {
        let unused = {
            let mut jpeg = self.jpeg.lock().unwrap();
            let mut sinks = self.sinks.lock().unwrap();
            sinks.remove(&id);
            self.frames.lock().unwrap().remove(&id);
            if let Some(viewer) = jpeg.as_ref() {
                viewer.forget(id);
            }
            if !sinks.values().any(|(_, s)| matches!(s, Sink::Jpeg)) { jpeg.take() } else { None }
        };
        drop_viewer_in_background(unused);
    }

    fn clear(&self) {
        // Отсоединяем старый декодер до очистки подписок; его последний
        // callback проверит поколение даже при повторном использовании id.
        let decoder = {
            let mut jpeg = self.jpeg.lock().unwrap();
            let mut sinks = self.sinks.lock().unwrap();
            {
                let mut send = self.requests.send.lock().unwrap();
                self.requests.generation.fetch_add(1, Ordering::Relaxed);
                *send = None;
            }
            if let Some(viewer) = jpeg.as_ref() {
                for id in sinks.keys() {
                    viewer.forget(*id);
                }
            }
            sinks.clear();
            self.frames.lock().unwrap().clear();
            jpeg.take()
        };
        drop_viewer_in_background(decoder);
    }

    fn push_jpeg_if_subscribed(
        &self,
        generation: u64,
        from: PeerId,
        header: VideoHeader,
        data: Vec<u8>,
        start: impl FnOnce() -> Option<Viewer>,
    ) -> bool {
        let mut jpeg = self.jpeg.lock().unwrap();
        if self.generation() != generation {
            return false;
        }
        // Перепроверяем подписку под замком jpeg (порядок jpeg -> sinks), чтобы
        // не поднять осиротевший поток декодера после отписки или смены на Direct.
        let subscribed = matches!(self.sinks.lock().unwrap().get(&from), Some((_, Sink::Jpeg)));
        if !subscribed {
            return false;
        }
        if jpeg.is_none() {
            *jpeg = start();
        }
        if let Some(viewer) = jpeg.as_ref() {
            // Не успевает — кадр выброшен; декодер заметит пропуск и попросит
            // опорный кадр.
            viewer.push(from, header, data);
            return true;
        }
        false
    }

    fn save_jpeg(&self, generation: u64, id: PeerId, jpeg: Vec<u8>) -> bool {
        let sinks = self.sinks.lock().unwrap();
        if self.generation() != generation || !matches!(sinks.get(&id), Some((_, Sink::Jpeg))) {
            return false;
        }
        self.frames.lock().unwrap().insert(id, Arc::new(jpeg));
        true
    }
}

/// Новый звонок: опорные кадры просим уже у него.
pub fn set_requester(app: &AppHandle, requester: KeyframeRequester) {
    app.state::<Screens>().set_requester(move |id| requester.request(id));
}

/// Метка окна просмотра экрана участника `id`.
pub fn window_label(id: PeerId) -> String {
    format!("screen-{id}")
}

/// Участник из метки окна просмотра.
#[cfg(desktop)]
pub fn peer_of_window(label: &str) -> Option<PeerId> {
    label.strip_prefix("screen-")?.parse().ok()
}

/// Пришёл кадр экрана, который мы смотрим.
pub fn on_packet(app: &AppHandle, from: PeerId, header: VideoHeader, data: Vec<u8>) {
    #[cfg(desktop)]
    if app.state::<AppState>().is_window_hidden(&window_label(from)) {
        return;
    }
    #[cfg(mobile)]
    if app.state::<AppState>().main_hidden.load(Ordering::Relaxed) {
        return;
    }
    let call_generation = app.state::<AppState>().generation.load(Ordering::SeqCst);
    let screens = app.state::<Screens>();
    let (direct, generation) = {
        let sinks = screens.sinks.lock().unwrap();
        let channel = match sinks.get(&from) {
            Some((tok, Sink::Direct(channel))) => Some((*tok, channel.clone())),
            Some((_, Sink::Jpeg)) => None,
            // Окно ещё не открылось — подписавшись, оно само попросит опорный кадр.
            None => return,
        };
        (channel, screens.generation())
    };
    if let Some((tok, channel)) = direct {
        let mut packet = Vec::with_capacity(VideoHeader::LEN + data.len());
        header.encode(&mut packet);
        packet.extend_from_slice(&data);
        if channel.send(InvokeResponseBody::Raw(packet)).is_err() && screens.unsubscribe(from, tok)
        {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let state = app.state::<AppState>();
                let call = state.call.lock().await;
                let screens = app.state::<Screens>();
                if state.generation.load(Ordering::SeqCst) == call_generation
                    && screens.generation() == generation
                    && !screens.has_sink(from)
                    && let Some(call) = call.as_ref()
                {
                    call.watch(from, false);
                }
            });
        }
        return;
    }
    let frames_app = app.clone();
    screens.push_jpeg_if_subscribed(generation, from, header, data, move || {
        let requester = frames_app.state::<Screens>().jpeg_requester(generation);
        Viewer::start(move |frame| on_frame(&frames_app, generation, frame), requester)
            .map_err(|e| eprintln!("{e:#}"))
            .ok()
    });
}

#[derive(Serialize, Clone)]
struct FrameReady {
    id: PeerId,
    n: u64,
    width: u32,
    height: u32,
}

/// Готов JPEG-кадр: запоминаем и сообщаем его окну.
fn on_frame(app: &AppHandle, generation: u64, frame: ViewerFrame) {
    #[cfg(desktop)]
    let target = window_label(frame.from);
    #[cfg(desktop)]
    if app.state::<AppState>().is_window_hidden(&target) {
        return;
    }
    #[cfg(mobile)]
    let target = "main";
    #[cfg(mobile)]
    if app.state::<AppState>().main_hidden.load(Ordering::Relaxed) {
        return;
    }
    let screens = app.state::<Screens>();
    if !screens.save_jpeg(generation, frame.from, frame.jpeg) {
        return;
    }
    let n = screens.counter.fetch_add(1, Ordering::Relaxed) + 1;
    let event = FrameReady { id: frame.from, n, width: frame.width, height: frame.height };
    let _ = app.emit_to(target, "screen-frame", event);
}

/// Окно просмотра готово принимать кадры: `direct` — само декодирует H.264
/// (кадры придут в `channel`), иначе — показывает JPEG.
#[tauri::command]
pub fn subscribe_screen(
    app: AppHandle,
    id: PeerId,
    direct: bool,
    token: Option<u64>,
    channel: Channel<InvokeResponseBody>,
) -> u64 {
    let screens = app.state::<Screens>();
    let token = token.unwrap_or_else(|| screens.allocate_token());
    let sink = if direct { Sink::Direct(channel) } else { Sink::Jpeg };
    if screens.subscribe(id, sink, token) {
        // Декодеру нужно начать с опорного кадра.
        screens.request_keyframe(id);
    }
    token
}

/// Окно просмотра потеряло кадр — нужен опорный.
#[tauri::command]
pub fn request_keyframe(app: AppHandle, id: PeerId) {
    app.state::<Screens>().request_keyframe(id);
}

/// Участник закончил показ или ушёл: закрываем его окно.
pub fn close_viewer(app: &AppHandle, id: PeerId) {
    app.state::<Screens>().forget(id);
    if let Some(window) = app.get_webview_window(&window_label(id)) {
        let _ = window.close();
    }
}

/// Закрывает все окна просмотра (звонок закончился).
pub fn close_all_viewers(app: &AppHandle) {
    app.state::<Screens>().clear();
    #[cfg(desktop)]
    for (label, window) in app.webview_windows() {
        if peer_of_window(&label).is_some() {
            let _ = window.close();
        }
    }
}

/// Отдаёт окну просмотра JPEG-кадр по адресу `/<id>/<номер>` (косая черта
/// может прийти закодированной: `/3%2F17`, поэтому берём просто первые цифры).
pub fn protocol(app: &AppHandle, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let path = request.uri().path().trim_start_matches('/');
    let digits: String = path.chars().take_while(char::is_ascii_digit).collect();
    let id = digits.parse().ok();
    let frame =
        id.and_then(|id: PeerId| app.state::<Screens>().frames.lock().unwrap().get(&id).cloned());
    match frame {
        Some(jpeg) => Response::builder()
            .header("Content-Type", "image/jpeg")
            .header("Cache-Control", "no-store")
            .body(Arc::try_unwrap(jpeg).unwrap_or_else(|a| (*a).clone()))
            .unwrap_or_default(),
        None => {
            Response::builder().status(StatusCode::NOT_FOUND).body(Vec::new()).unwrap_or_default()
        }
    }
}

#[derive(Serialize)]
pub struct SourceInfo {
    id: String,
    name: String,
    window: bool,
}

/// Что можно показать: мониторы и окна.
#[tauri::command]
pub async fn screen_sources() -> CmdResult<Vec<SourceInfo>> {
    let sources = tauri::async_runtime::spawn_blocking(vwf_client::screen::sources)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    Ok(sources
        .into_iter()
        .map(|s| SourceInfo { id: s.id, name: s.name, window: s.window })
        .collect())
}

/// Начинает показ. `max_height` — 720, 1080 или 0 (как на экране).
#[tauri::command]
pub async fn start_share(
    state: State<'_, AppState>,
    source: String,
    max_height: u32,
    fps: u32,
) -> CmdResult<()> {
    let media = {
        let call = state.call.lock().await;
        call.as_ref().ok_or("нет связи с комнатой")?.media()
    };
    let settings = ShareSettings { max_height, fps: fps.clamp(5, 60) };
    tauri::async_runtime::spawn_blocking(move || media.start_share(&source, settings))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("не удалось начать показ: {e:#}"))
}

#[tauri::command]
pub async fn stop_share(state: State<'_, AppState>) -> CmdResult<()> {
    let media = state.call.lock().await.as_ref().map(vwf_client::call::Call::media);
    if let Some(media) = media {
        let _ = tauri::async_runtime::spawn_blocking(move || media.stop_share()).await;
    }
    Ok(())
}

/// Открывает окно с экраном участника `id` (или показывает уже открытое).
#[tauri::command]
pub async fn open_viewer(
    app: AppHandle,
    state: State<'_, AppState>,
    id: PeerId,
    name: String,
) -> CmdResult<()> {
    open_viewer_window(app, state, id, name).await
}

/// На телефоне отдельных окон нет: только просим сервер присылать кадры,
/// а показывает их сам интерфейс (он же подписывается на них).
#[cfg(mobile)]
async fn open_viewer_window(
    _app: AppHandle,
    state: State<'_, AppState>,
    id: PeerId,
    _name: String,
) -> CmdResult<()> {
    let call = state.call.lock().await;
    let call = call.as_ref().ok_or("нет связи с комнатой")?;
    call.watch(id, true);
    Ok(())
}

/// Просмотр закрыт (на телефоне — слой в главном окне): кадры больше не нужны.
#[tauri::command]
pub async fn stop_watching(app: AppHandle, id: PeerId, token: Option<u64>) {
    stop(&app, id, None, token).await;
}

async fn stop(app: &AppHandle, id: PeerId, generation: Option<u64>, token: Option<u64>) {
    let state = app.state::<AppState>();
    let call = state.call.lock().await;
    let screens = app.state::<Screens>();
    if generation.is_some_and(|generation| generation != screens.generation()) {
        return;
    }
    if let Some(token) = token {
        if !screens.unsubscribe(id, token) {
            return;
        }
    } else {
        screens.forget(id);
    }
    if let Some(call) = call.as_ref() {
        call.watch(id, false);
    }
}

#[cfg(desktop)]
async fn open_viewer_window(
    app: AppHandle,
    state: State<'_, AppState>,
    id: PeerId,
    name: String,
) -> CmdResult<()> {
    let label = window_label(id);
    if let Some(window) = app.get_webview_window(&label) {
        let _ = window.unminimize();
        let _ = window.set_focus();
        return Ok(());
    }
    let (generation, screen_generation) = {
        let call = state.call.lock().await;
        let call = call.as_ref().ok_or("нет связи с комнатой")?;
        call.watch(id, true);
        (state.generation.load(Ordering::SeqCst), app.state::<Screens>().generation())
    };
    let query: String = url_escape(&name);
    let opened = WebviewWindowBuilder::new(
        &app,
        &label,
        WebviewUrl::App(format!("viewer.html?id={id}&name={query}").into()),
    )
    .title(format!("{name} — экран · Поигрулькины"))
    .inner_size(1280.0, 760.0)
    .min_inner_size(480.0, 300.0)
    .build();
    match opened {
        Ok(window) => {
            let close_app = app.clone();
            window.on_window_event(move |event| {
                if matches!(event, tauri::WindowEvent::Destroyed) {
                    let app = close_app.clone();
                    tauri::async_runtime::spawn(async move {
                        stop(&app, id, Some(screen_generation), None).await;
                    });
                }
            });
            if state.generation.load(Ordering::SeqCst) != generation
                || app.state::<Screens>().generation() != screen_generation
            {
                let _ = window.close();
                return Err("просмотр отменён: звонок завершён".into());
            }
            Ok(())
        }
        // Два открытия одного экрана могли опередить друг друга.
        Err(_) if app.get_webview_window(&label).is_some() => Ok(()),
        Err(e) => {
            let call = state.call.lock().await;
            if state.generation.load(Ordering::SeqCst) == generation
                && app.state::<Screens>().generation() == screen_generation
                && let Some(call) = call.as_ref()
            {
                call.watch(id, false);
            }
            Err(format!("не удалось открыть окно: {e}"))
        }
    }
}

#[cfg(desktop)]
/// Кодирует строку для адреса (имя участника в параметре окна просмотра).
fn url_escape(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_viewer_requests_from_the_current_call() {
        use std::sync::mpsc::channel;
        use std::time::Duration;

        let screens = Screens::default();
        let (tx, rx) = channel();
        let old = tx.clone();
        screens.set_requester(move |id| old.send(("old", id)).unwrap());
        let generation = screens.generation();
        let late = screens.jpeg_requester(generation);
        let viewer = Viewer::start(drop, screens.jpeg_requester(generation)).unwrap();
        let delta = VideoHeader {
            frame: 1,
            keyframe: false,
            width: 16,
            height: 16,
            kind: vwf_proto::VideoKind::Screen,
            layer: 0,
        };
        let timeout = Duration::from_secs(2);
        viewer.push(1, delta, vec![]);
        assert_eq!(rx.recv_timeout(timeout).unwrap(), ("old", 1));

        let new = tx.clone();
        screens.set_requester(move |id| new.send(("new", id)).unwrap());
        viewer.push(2, delta, vec![]);
        assert_eq!(rx.recv_timeout(timeout).unwrap(), ("new", 2));

        screens.clear();
        screens.set_requester(move |id| tx.send(("next call", id)).unwrap());
        late(2);
        screens.jpeg_requester(screens.generation())(2);
        assert_eq!(rx.recv_timeout(timeout).unwrap(), ("next call", 2));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn clear_removes_subscriptions_and_rejects_old_jpeg() {
        let screens = Screens::default();
        assert!(screens.subscribe(1, Sink::Jpeg, 1));
        assert!(screens.save_jpeg(0, 1, vec![1]));
        screens.clear();
        assert!(screens.sinks.lock().unwrap().is_empty());
        assert!(screens.frames.lock().unwrap().is_empty());
        assert!(screens.subscribe(1, Sink::Jpeg, 2));
        assert!(!screens.save_jpeg(0, 1, vec![2]));
        assert!(screens.frames.lock().unwrap().is_empty());
    }

    #[test]
    fn stale_viewer_token_cannot_close_reopened_viewer() {
        let screens = Screens::default();
        assert!(screens.subscribe(5, Sink::Jpeg, 1));
        assert!(screens.subscribe(5, Sink::Jpeg, 2));
        assert!(!screens.subscribe(5, Sink::Jpeg, 1));
        assert!(!screens.unsubscribe(5, 1));
        assert!(screens.has_sink(5));
        assert!(screens.unsubscribe(5, 2));
        assert!(!screens.has_sink(5));
    }

    #[test]
    fn jpeg_push_does_not_start_decoder_without_jpeg_sink() {
        let screens = Screens::default();
        let header = VideoHeader {
            frame: 1,
            keyframe: true,
            width: 16,
            height: 16,
            kind: vwf_proto::VideoKind::Screen,
            layer: 0,
        };
        let mut started = false;
        assert!(!screens.push_jpeg_if_subscribed(0, 5, header, vec![], || {
            started = true;
            None
        }));
        assert!(!started);

        assert!(screens.subscribe(5, Sink::Direct(Channel::new(|_| Ok(()))), 1));
        assert!(!screens.push_jpeg_if_subscribed(0, 5, header, vec![], || {
            started = true;
            None
        }));
        assert!(!started);
    }
}
