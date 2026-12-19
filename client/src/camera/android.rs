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
        let evicted = {
            let mut slot = self.state.lock().unwrap_or_else(|e| e.into_inner());
            slot.closed = true;
            slot.frame.take()
        };
        self.changed.notify_all();
        drop(evicted);
    }
}

/// Открыта ли сейчас камера Android (чтобы JNI не копировал кадры впустую).
pub fn is_active() -> bool {
    SINK.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

pub fn cameras() -> Vec<CameraInfo> {
    vec![
        CameraInfo { id: "front".into(), name: "Фронтальная".into() },
        CameraInfo { id: "back".into(), name: "Основная".into() },
    ]
}

pub fn open(_id: &str) -> anyhow::Result<Box<dyn CameraSource>> {
    let latest = Arc::new(Latest::default());
    let previous = SINK.lock().unwrap_or_else(|e| e.into_inner()).replace(latest.clone());
    if let Some(previous) = previous {
        previous.close();
    }
    Ok(Box::new(AndroidCamera(latest)))
}

/// Новый кадр вытесняет предыдущий, чтобы кодер не копил задержку.
pub fn push_frame(frame: I420) {
    let Some(latest) = SINK.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let (notify, evicted) = {
        let mut slot = latest.state.lock().unwrap_or_else(|e| e.into_inner());
        if slot.closed { (false, Some(frame)) } else { (true, slot.frame.replace(frame)) }
    };
    if notify {
        latest.changed.notify_one();
    }
    drop(evicted);
}

struct AndroidCamera(Arc<Latest>);

impl CameraSource for AndroidCamera {
    fn frame(&mut self, deadline: Instant) -> anyhow::Result<Option<I420>> {
        let guard = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        let (mut slot, _) = self
            .0
            .changed
            .wait_timeout_while(guard, deadline.saturating_duration_since(Instant::now()), |slot| {
                slot.frame.is_none() && !slot.closed
            })
            .unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(!slot.closed, "камера отключилась");
        Ok(slot.frame.take())
    }

    fn waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let latest = Arc::clone(&self.0);
        Some(Arc::new(move || latest.close()))
    }
}

impl Drop for AndroidCamera {
    fn drop(&mut self) {
        let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
        if sink.as_ref().is_some_and(|latest| Arc::ptr_eq(latest, &self.0)) {
            *sink = None;
        }
        drop(sink);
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
        assert!(is_active());
        drop(current);
        assert!(!is_active());
    }
}
