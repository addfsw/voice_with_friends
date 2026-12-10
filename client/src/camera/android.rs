//! Камера Android. Кадры снимает CameraX в Kotlin (`CameraCapture.kt`) и
//! через JNI (`app/src/android.rs`) кладёт сюда, в [`push_frame`]. Какую
//! камеру включить (фронтальную или основную), решает Kotlin: окно говорит
//! ему об этом само.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use super::{CameraInfo, CameraSource, I420};

/// Слот принадлежит ровно одному открытию камеры: позднее закрытие старого
/// источника не должно отключать новый.
static SINK: Mutex<Option<Arc<Latest>>> = Mutex::new(None);

#[derive(Default)]
struct Latest {
    state: Mutex<Slot>,
    changed: Condvar,
}

#[derive(Default)]
struct Slot {
    frame: Option<I420>,
    closed: bool,
}

impl Latest {
    fn close(&self) {
        let mut slot = self.state.lock().unwrap();
        slot.closed = true;
        slot.frame = None;
        self.changed.notify_all();
    }
}

pub fn cameras() -> Vec<CameraInfo> {
    vec![
        CameraInfo { id: "front".into(), name: "Фронтальная".into() },
        CameraInfo { id: "back".into(), name: "Основная".into() },
    ]
}

pub fn open(_id: &str) -> anyhow::Result<Box<dyn CameraSource>> {
    let latest = Arc::new(Latest::default());
    if let Some(previous) = SINK.lock().unwrap().replace(latest.clone()) {
        previous.close();
    }
    Ok(Box::new(AndroidCamera(latest)))
}

/// Новый кадр вытесняет предыдущий, чтобы кодер не копил задержку.
pub fn push_frame(frame: I420) {
    if let Some(latest) = SINK.lock().unwrap().as_ref() {
        latest.state.lock().unwrap().frame = Some(frame);
        latest.changed.notify_one();
    }
}

struct AndroidCamera(Arc<Latest>);

impl CameraSource for AndroidCamera {
    fn frame(&mut self, deadline: Instant) -> anyhow::Result<Option<I420>> {
        let guard = self.0.state.lock().unwrap();
        let (mut slot, _) = self
            .0
            .changed
            .wait_timeout_while(guard, deadline.saturating_duration_since(Instant::now()), |slot| {
                slot.frame.is_none() && !slot.closed
            })
            .unwrap();
        anyhow::ensure!(!slot.closed, "камера отключилась");
        Ok(slot.frame.take())
    }
}

impl Drop for AndroidCamera {
    fn drop(&mut self) {
        let mut sink = SINK.lock().unwrap();
        if sink.as_ref().is_some_and(|latest| Arc::ptr_eq(latest, &self.0)) {
            *sink = None;
        }
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_android_frame_replaces_older_frames() {
        let mut old = open("front").unwrap();
        let mut current = open("back").unwrap();
        assert!(old.frame(Instant::now()).is_err());
        drop(old);
        for number in 1..=5 {
            let mut image = I420::new(2, 2);
            image.data[0] = number;
            push_frame(image);
        }
        let frame = current.frame(Instant::now()).unwrap().unwrap();
        assert_eq!(frame.data[0], 5);
        assert!(current.frame(Instant::now()).unwrap().is_none());
    }
}
