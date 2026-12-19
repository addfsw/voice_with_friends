//! Джиттер-буфер: сглаживает неравномерность доставки пакетов.
//!
//! Отправитель шлёт кадр ровно каждые 20 мс, но по сети они приходят то пачкой,
//! то с опозданием, иногда не по порядку или не приходят вовсе. Буфер придерживает
//! пакеты и выдаёт строго по одному кадру на каждые 20 мс воспроизведения,
//! по порядку номеров.
//!
//! Сколько придерживать, буфер решает сам. Номер кадра `seq` у отправителя растёт
//! на 1 каждые 20 мс, даже в тишине, когда пакеты не отправляются. Поэтому
//! `время прихода − seq × 20 мс` — это задержка пакета в сети плюс постоянное
//! смещение часов. Разброс этой величины по последним пакетам и есть джиттер.
//! Начало фразы откладывается так, чтобы 95 % недавних пакетов успевали
//! к своему времени, плюс небольшой запас. Редкие выбросы (одна пачка
//! опоздавших пакетов) задержку не раздувают: такие пакеты заменит FEC/PLC.
//! В локальной сети задержка получается несколько миллисекунд, в плохом Wi-Fi — десятки.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;
use vwf_proto::FRAME_MS;

/// Если пропало больше кадров подряд, не пытаемся «замазывать» дыру,
/// а сразу прыгаем к ближайшему имеющемуся пакету.
const MAX_GAP: i64 = 25;
/// Жёсткий предел на число хранимых пакетов.
const CAPACITY: usize = 100;
/// По скольким последним пакетам оценивать джиттер (~5 с речи).
const HISTORY: usize = 250;
/// Старые замеры задержки вытесняем, чтобы дрейф часов не раздувал буфер.
const TRANSIT_MAX_AGE: Duration = Duration::from_secs(12);
/// После долгой паузы начинаем оценку джиттера заново.
const TRANSIT_RESET_GAP: Duration = Duration::from_secs(5);
/// Больше этого задержку не наращиваем, даже если сеть совсем плохая.
const MAX_DELAY_MS: f64 = 300.0;
/// Какая доля недавних пакетов должна успевать вовремя.
const ON_TIME_QUANTILE: f64 = 0.95;
/// Если пакет следующего кадра не пришёл и дальше пусто, столько кадров
/// (60 мс) «досочиняет» декодер, прежде чем считать, что человек замолчал.
/// Опоздавший пакет так звучит почти незаметно, а не провалом с паузой.
const BRIDGE_FRAMES: u32 = 3;

/// Счётчики для диагностики.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitterStats {
    /// Сколько пакетов пришло.
    pub received: u64,
    /// Пришли, когда их время уже прошло (выброшены).
    pub late: u64,
    /// Кадры, вместо которых звучала «досочинённая» замена: пакет потерян.
    pub lost: u64,
    /// Выброшены из переполненного буфера (пачка после затора, дрейф часов).
    pub trimmed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Delay {
    /// Подстраиваться под сеть: измеренный джиттер + запас `margin_ms`.
    Adaptive { margin_ms: f64 },
    /// Постоянная задержка, мс.
    Fixed(f64),
}

impl Default for Delay {
    fn default() -> Self {
        Delay::Adaptive { margin_ms: 10.0 }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pop {
    /// Есть пакет для этого кадра.
    Packet(Bytes),
    /// Пакет потерян. Если пришёл следующий пакет — в нём может быть
    /// избыточная копия потерянного кадра (Opus in-band FEC).
    Lost { next: Option<Bytes> },
    /// Этот участник сейчас молчит (или его фраза ещё не «созрела»).
    Idle,
}

pub struct JitterBuffer {
    packets: BTreeMap<i64, Bytes>,
    next_seq: i64,
    latest_received: Option<i64>,
    /// Последний кадр, который уже проигран (или признан потерянным).
    /// Всё, что не новее него, пришло слишком поздно.
    last_played: Option<i64>,
    playing: bool,
    delay: Delay,
    /// Точка отсчёта времени для этого собеседника.
    epoch: Instant,
    /// `(момент прихода, время прихода − seq × 20 мс)` для последних пакетов, мс.
    transit: VecDeque<(Instant, f64)>,
    /// Когда приходил предыдущий пакет (для сброса оценки после долгой тишины).
    last_packet_at: Option<Instant>,
    /// Предаллоцированный буфер для вычисления квантиля без аллокаций в куче.
    scratch: [f64; HISTORY],
    /// `(минимум, 95-й процентиль)` по `transit`, пересчитывается лениво.
    transit_range: (f64, f64),
    transit_dirty: bool,
    /// Сколько кадров подряд уже «досочинено» в ожидании опоздавшего пакета.
    bridged: u32,
    stats: JitterStats,
}

impl JitterBuffer {
    pub fn new(delay: Delay, now: Instant) -> Self {
        Self {
            packets: BTreeMap::new(),
            next_seq: 0,
            latest_received: None,
            last_played: None,
            playing: false,
            delay,
            epoch: now,
            transit: VecDeque::with_capacity(HISTORY),
            last_packet_at: None,
            scratch: [0.0; HISTORY],
            transit_range: (0.0, 0.0),
            transit_dirty: false,
            bridged: 0,
            stats: JitterStats::default(),
        }
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    pub fn push(&mut self, seq: u32, packet: Bytes, now: Instant) {
        // Разворачиваем номер вокруг последнего пакета: сохраняются порядок в BTreeMap
        // и шкала времени джиттера при переходе 0xffffffff → 0 и перестановках пакетов.
        let seq = self
            .latest_received
            .map_or(i64::from(seq), |last| last + i64::from(seq.wrapping_sub(last as u32) as i32));
        self.latest_received = Some(self.latest_received.map_or(seq, |last| last.max(seq)));

        if self
            .last_packet_at
            .is_some_and(|prev| now.saturating_duration_since(prev) > TRANSIT_RESET_GAP)
        {
            self.transit.clear();
            self.transit_range = (0.0, 0.0);
            self.transit_dirty = false;
        }
        self.last_packet_at = Some(now);
        while self
            .transit
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > TRANSIT_MAX_AGE)
        {
            self.transit.pop_front();
        }
        if self.transit.len() == HISTORY {
            self.transit.pop_front();
        }
        self.transit.push_back((now, self.ms_since_epoch(now) - seq_ms(seq)));
        self.transit_dirty = true;

        self.stats.received += 1;
        if self.last_played.is_some_and(|last| seq <= last) {
            self.stats.late += 1;
            return; // опоздал: его время уже прошло
        }
        if self.packets.len() >= CAPACITY {
            self.packets.pop_first();
        }
        self.packets.insert(seq, packet);
    }

    /// Текущая задержка воспроизведения сверх минимальной сетевой, мс.
    pub fn delay_ms(&mut self) -> f64 {
        match self.delay {
            Delay::Fixed(ms) => ms,
            Delay::Adaptive { margin_ms } => {
                self.refresh_transit_range();
                let (min, high) = self.transit_range;
                (high - min + margin_ms).min(MAX_DELAY_MS)
            }
        }
    }

    /// Выдаёт содержимое следующего 20-мс кадра.
    pub fn pop(&mut self, now: Instant) -> Pop {
        if !self.playing {
            let Some(first) = self.first_seq() else { return Pop::Idle };
            // Когда кадр `first` должен зазвучать: момент, когда он пришёл бы
            // при самой быстрой недавней доставке, плюс задержка буфера.
            self.refresh_transit_range();
            let (min_transit, _) = self.transit_range;
            let play_at = seq_ms(first) + min_transit + self.delay_ms();
            if self.ms_since_epoch(now) < play_at {
                return Pop::Idle;
            }
            self.playing = true;
            self.next_seq = first;
        }

        // Буфер раздулся (пачка пакетов после задержки в сети, или часы отправителя
        // идут чуть быстрее наших): выкидываем лишнее старое, чтобы не копить задержку.
        // При медленном дрейфе часов это пропуск одного кадра раз в несколько минут.
        let max = (self.delay_ms() / FRAME_MS as f64).ceil() as usize + 3;
        if self.packets.len() > max {
            while self.packets.len() > max {
                self.packets.pop_first();
                self.stats.trimmed += 1;
            }
            self.next_seq = self.next_seq.max(self.first_seq().expect("буфер не пуст"));
        }

        let seq = self.next_seq;
        if let Some(packet) = self.packets.remove(&seq) {
            self.bridged = 0;
            self.mark_played(seq);
            return Pop::Packet(packet);
        }

        let Some(first) = self.first_seq() else {
            // Пакеты кончились. Может, следующий просто опаздывает: пару кадров
            // «досочинит» декодер (PLC) — это почти не слышно, в отличие от
            // паузы с перезапуском фразы.
            if self.bridged < BRIDGE_FRAMES {
                self.bridged += 1;
                self.mark_played(seq);
                return Pop::Lost { next: None };
            }
            // Пакетов нет и дальше: человек замолчал или сеть надолго пропала.
            // Следующую фразу снова начнём с выдержки `delay_ms`.
            self.playing = false;
            self.bridged = 0;
            return Pop::Idle;
        };

        if first - seq > MAX_GAP {
            self.next_seq = first;
            return self.pop(now);
        }

        self.bridged = 0;
        self.stats.lost += 1;
        self.mark_played(seq);
        Pop::Lost { next: self.packets.get(&(seq + 1)).cloned() }
    }

    /// Сколько кадров лежит в буфере.
    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    fn ms_since_epoch(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.epoch).as_secs_f64() * 1000.0
    }

    fn first_seq(&self) -> Option<i64> {
        self.packets.first_key_value().map(|(s, _)| *s)
    }

    fn mark_played(&mut self, seq: i64) {
        self.last_played = Some(seq);
        self.next_seq = seq + 1;
    }

    fn refresh_transit_range(&mut self) {
        if !self.transit_dirty {
            return;
        }
        self.transit_range = match self.delay {
            Delay::Fixed(_) => {
                // Для фиксированной задержки нужен только минимум, 95-й процентиль не считаем.
                let min =
                    self.transit.iter().map(|&(_, v)| v).min_by(f64::total_cmp).unwrap_or(0.0);
                (min, min)
            }
            Delay::Adaptive { .. } => {
                let len = self.transit.len();
                if len == 0 {
                    (0.0, 0.0)
                } else {
                    for (dst, &(_, v)) in self.scratch[..len].iter_mut().zip(self.transit.iter()) {
                        *dst = v;
                    }
                    let slice = &mut self.scratch[..len];
                    let high_idx = ((len - 1) as f64 * ON_TIME_QUANTILE).round() as usize;
                    let (_, &mut high, _) = slice.select_nth_unstable_by(high_idx, f64::total_cmp);
                    let min =
                        slice[..=high_idx].iter().copied().min_by(f64::total_cmp).unwrap_or(high);
                    (min, high)
                }
            }
        };
        self.transit_dirty = false;
    }
}

fn seq_ms(seq: i64) -> f64 {
    seq as f64 * FRAME_MS as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn p(seq: u32) -> Bytes {
        Bytes::copy_from_slice(&[seq as u8])
    }

    /// Виртуальное время: `at(ms)` — момент через `ms` миллисекунд после старта.
    struct Clock(Instant);

    impl Clock {
        fn at(&self, ms: u64) -> Instant {
            self.0 + Duration::from_millis(ms)
        }
    }

    fn setup(delay: Delay) -> (JitterBuffer, Clock) {
        let start = Instant::now();
        (JitterBuffer::new(delay, start), Clock(start))
    }

    #[test]
    fn jitter_orders_packets_across_wrap() {
        let (mut jb, t) = setup(Delay::Fixed(0.0));
        jb.push(u32::MAX - 1, p(u32::MAX - 1), t.at(0));
        assert_eq!(jb.pop(t.at(0)), Pop::Packet(p(u32::MAX - 1)));
        for (at, seq) in [(40, 0), (41, u32::MAX), (60, 1)] {
            jb.push(seq, p(seq), t.at(at));
        }
        assert_eq!(jb.pop(t.at(60)), Pop::Packet(p(u32::MAX)));
        assert_eq!(jb.pop(t.at(80)), Pop::Packet(p(0)));
        assert_eq!(jb.pop(t.at(100)), Pop::Packet(p(1)));
    }

    #[test]
    fn fixed_delay_holds_first_packet() {
        let (mut jb, t) = setup(Delay::Fixed(30.0));
        jb.push(0, p(0), t.at(0));
        assert_eq!(jb.pop(t.at(10)), Pop::Idle);
        assert_eq!(jb.pop(t.at(29)), Pop::Idle);
        assert_eq!(jb.pop(t.at(30)), Pop::Packet(p(0)));
        jb.push(1, p(1), t.at(20));
        assert_eq!(jb.pop(t.at(50)), Pop::Packet(p(1)));
        // Дальше пусто: три кадра «досочиняются», потом — тишина.
        for ms in [70, 90, 110] {
            assert_eq!(jb.pop(t.at(ms)), Pop::Lost { next: None });
        }
        assert_eq!(jb.pop(t.at(130)), Pop::Idle);
    }

    #[test]
    fn late_packet_is_bridged_without_pause() {
        let (mut jb, t) = setup(Delay::Fixed(0.0));
        jb.push(0, p(0), t.at(0));
        assert_eq!(jb.pop(t.at(0)), Pop::Packet(p(0)));
        // Пакет 1 задержался в сети: вместо паузы — замена, и дальше без перерыва.
        assert_eq!(jb.pop(t.at(20)), Pop::Lost { next: None });
        jb.push(1, p(1), t.at(30));
        jb.push(2, p(2), t.at(40));
        assert_eq!(jb.pop(t.at(40)), Pop::Packet(p(2)));
        let stats = jb.stats();
        assert_eq!((stats.received, stats.late, stats.lost), (3, 1, 0));
    }

    #[test]
    fn adaptive_delay_follows_measured_jitter() {
        let (mut jb, t) = setup(Delay::Adaptive { margin_ms: 10.0 });
        // Ровная сеть: задержка — только запас.
        for seq in 0..10 {
            jb.push(seq, p(seq), t.at(seq as u64 * 20));
        }
        assert!((jb.delay_ms() - 10.0).abs() < 1e-6, "{}", jb.delay_ms());
        // Сеть стала неровной: каждый второй пакет опаздывает на 35 мс.
        for seq in 10..30 {
            let lag = if seq % 2 == 0 { 35 } else { 0 };
            jb.push(seq, p(seq), t.at(seq as u64 * 20 + lag));
        }
        assert!((jb.delay_ms() - 45.0).abs() < 1e-6, "{}", jb.delay_ms());
    }

    #[test]
    fn rare_outliers_do_not_inflate_delay() {
        let (mut jb, t) = setup(Delay::Adaptive { margin_ms: 10.0 });
        for seq in 0..100 {
            // Одна пачка: кадры 50..=52 застряли и пришли вместе на 60 мс позже.
            let at = if (50..=52).contains(&seq) { 52 * 20 + 60 } else { seq as u64 * 20 };
            jb.push(seq, p(seq), t.at(at));
        }
        assert!((jb.delay_ms() - 10.0).abs() < 1e-6, "{}", jb.delay_ms());
    }

    #[test]
    fn late_first_packet_does_not_add_delay() {
        let (mut jb, t) = setup(Delay::Adaptive { margin_ms: 10.0 });
        // История: задержки 0 и 30 мс вперемешку, 95-й процентиль — 30 мс.
        jb.push(0, p(0), t.at(0));
        jb.push(1, p(1), t.at(50));
        while jb.pop(t.at(100)) != Pop::Idle {}
        // Новая фраза. Задержка буфера: 30 + 10 = 40 мс сверх самой быстрой доставки,
        // то есть кадр 10 должен зазвучать в 10 × 20 + 0 + 40 = 240 мс.
        // Он сам пришёл «медленно» (в 230 мс), поэтому ждёт всего 10 мс, а не 40.
        jb.push(10, p(10), t.at(230));
        assert_eq!(jb.pop(t.at(239)), Pop::Idle);
        assert_eq!(jb.pop(t.at(240)), Pop::Packet(p(10)));
    }

    #[test]
    fn lost_packet_offers_next_for_fec() {
        let (mut jb, t) = setup(Delay::Fixed(0.0));
        jb.push(0, p(0), t.at(0));
        jb.push(2, p(2), t.at(40));
        assert_eq!(jb.pop(t.at(40)), Pop::Packet(p(0)));
        jb.push(3, p(3), t.at(60));
        assert_eq!(jb.pop(t.at(60)), Pop::Lost { next: Some(p(2)) });
        assert_eq!(jb.pop(t.at(80)), Pop::Packet(p(2)));
        assert_eq!(jb.pop(t.at(100)), Pop::Packet(p(3)));
    }

    #[test]
    fn late_packet_is_dropped() {
        let (mut jb, t) = setup(Delay::Fixed(0.0));
        jb.push(5, p(5), t.at(100));
        jb.push(7, p(7), t.at(140));
        assert_eq!(jb.pop(t.at(140)), Pop::Packet(p(5)));
        assert_eq!(jb.pop(t.at(160)), Pop::Lost { next: Some(p(7)) });
        jb.push(6, p(6), t.at(170)); // опоздал
        assert_eq!(jb.pop(t.at(180)), Pop::Packet(p(7)));
        assert_eq!(jb.stats(), JitterStats { received: 3, late: 1, lost: 1, trimmed: 0 });
    }

    #[test]
    fn overfull_buffer_drops_oldest() {
        let (mut jb, t) = setup(Delay::Fixed(40.0));
        // 20 пакетов пришли одной пачкой после затора в сети.
        for s in 0..20 {
            jb.push(s, p(s), t.at(400));
        }
        // max = 40/20 + 3 = 5 кадров: остаются 15..=19.
        assert_eq!(jb.pop(t.at(400)), Pop::Packet(p(15)));
        assert_eq!(jb.pop(t.at(420)), Pop::Packet(p(16)));
    }

    #[test]
    fn big_gap_is_skipped() {
        let (mut jb, t) = setup(Delay::Fixed(0.0));
        jb.push(0, p(0), t.at(0));
        jb.push(1, p(1), t.at(20));
        assert_eq!(jb.pop(t.at(20)), Pop::Packet(p(0)));
        jb.push(100, p(100), t.at(30));
        assert_eq!(jb.pop(t.at(40)), Pop::Packet(p(1)));
        assert_eq!(jb.pop(t.at(60)), Pop::Packet(p(100)));
    }

    #[test]
    fn clock_drift_after_silence_does_not_inflate_delay() {
        let (mut jb, t) = setup(Delay::Adaptive { margin_ms: 10.0 });
        for seq in 0..50u32 {
            jb.push(seq, p(seq), t.at(u64::from(seq) * 20));
        }
        // 20 минут тишины (60 000 кадров) + дрейф часов на 250 мс.
        let silence_frames = 20 * 60 * 50u32;
        let first_after = 50 + silence_frames;
        for i in 0..20u32 {
            let seq = first_after + i;
            jb.push(seq, p(seq), t.at(u64::from(seq) * 20 + 250));
        }
        assert!(jb.delay_ms() < 100.0, "delay pinned after silence: {}", jb.delay_ms());
    }
}
