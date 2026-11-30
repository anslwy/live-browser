use axum::body::{Body, Bytes};
use base64::Engine;
use chromiumoxide::cdp::browser_protocol::page::{
    EventScreencastFrame, EventScreencastVisibilityChanged, ScreencastFrameAckParams,
    StartScreencastFormat, StartScreencastParams, StopScreencastParams,
};
use chromiumoxide::page::Page;
use futures::StreamExt;
use std::convert::Infallible;
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};

const CDP_BUDGET: Duration = Duration::from_secs(3);
const HEARTBEAT: Duration = Duration::from_secs(5);
const FRAME_INTERVAL: Duration = Duration::from_millis(50);
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// A pull waits this long for a newer frame before answering "no change".
const PULL_WAIT: Duration = Duration::from_secs(10);
/// Keep capture running between consecutive pulls of a viewer.
const PULL_LINGER: Duration = Duration::from_secs(4);
/// A full-quality pull keeps the capture at full quality this long.
const FULL_DEMAND_TTL: Duration = Duration::from_secs(4);
const DEMAND_CHECK: Duration = Duration::from_secs(1);

/// Frame numbers are unique across captures so a viewer's `after` cursor
/// stays valid when capture restarts (profile switch, reconnect).
static FRAME_SEQ: AtomicU64 = AtomicU64::new(0);

/// One captured JPEG. `packet` carries the 4-byte big-endian length prefix
/// used by the push stream; pulls send `jpeg()`.
#[derive(Clone, Default)]
pub(crate) struct Frame {
    pub(crate) seq: u64,
    pub(crate) low: bool,
    packet: Bytes,
}

impl Frame {
    pub(crate) fn jpeg(&self) -> Bytes {
        self.packet.slice(4..)
    }
}

/// Capture settings. Chrome runs one screencast per tab, so the profile is
/// shared by every viewer of the tab: it is low only while every active
/// viewer asked for low data.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Profile {
    Full,
    Low,
}

impl Profile {
    /// (JPEG quality, max width, max height). Chrome scales the frame down
    /// keeping its aspect ratio; the remote viewport is never resized.
    fn params(self) -> (i64, i64, i64) {
        match self {
            Profile::Full => (70, 1920, 1440),
            Profile::Low => (40, 960, 720),
        }
    }
}

#[derive(Default)]
struct Demand {
    /// Push-stream viewers (older clients) and in-flight full pulls.
    full_active: AtomicUsize,
    last_full: Mutex<Option<Instant>>,
}

impl Demand {
    fn profile(&self) -> Profile {
        if self.full_active.load(Ordering::SeqCst) > 0 {
            return Profile::Full;
        }
        match *self.last_full.lock().unwrap() {
            Some(t) if t.elapsed() < FULL_DEMAND_TTL => Profile::Full,
            _ => Profile::Low,
        }
    }
}

/// Counts one full-quality viewer while alive; refreshes the TTL on drop.
struct FullGuard(Arc<Demand>);

impl FullGuard {
    fn new(demand: &Arc<Demand>) -> Self {
        demand.full_active.fetch_add(1, Ordering::SeqCst);
        FullGuard(demand.clone())
    }
}

impl Drop for FullGuard {
    fn drop(&mut self) {
        *self.0.last_full.lock().unwrap() = Some(Instant::now());
        self.0.full_active.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) enum Pull {
    Frame(Frame),
    /// Nothing newer within `PULL_WAIT`.
    Unchanged,
    /// Capture ended (tab gone, hidden, browser reset or shutdown).
    Gone,
}

/// One screencast per tab. Dropping the tab cancels capture and closes its
/// viewers, including when a browser reset reuses the numeric tab id.
#[derive(Default)]
pub(crate) struct ViewportStream {
    frames: Weak<watch::Sender<Frame>>,
    stop: Option<oneshot::Sender<()>>,
    demand: Arc<Demand>,
}

impl ViewportStream {
    fn receiver(&mut self, page: Page) -> watch::Receiver<Frame> {
        if let Some(active) = self.frames.upgrade() {
            return active.subscribe();
        }
        let (sender, receiver) = watch::channel(Frame::default());
        let sender = Arc::new(sender);
        self.frames = Arc::downgrade(&sender);
        let (stop, stopped) = oneshot::channel();
        self.stop = Some(stop);
        tokio::spawn(capture(page, sender, stopped, self.demand.clone()));
        receiver
    }

    /// Push stream of length-prefixed JPEGs (older clients and fallback).
    /// The viewer is treated as full quality.
    pub(crate) fn subscribe(&mut self, page: Page, shutdown: watch::Receiver<bool>) -> Body {
        let guard = FullGuard::new(&self.demand);
        let mut frames = self.receiver(page);
        frames.mark_changed(); // New viewers can show a cached frame immediately.
        Body::from_stream(futures::stream::unfold(
            (frames, shutdown, tokio::time::Instant::now(), guard),
            |(mut frames, mut shutdown, mut next_frame, guard)| async move {
                loop {
                    if *shutdown.borrow() {
                        return None;
                    }
                    let packet = tokio::select! {
                        biased;
                        _ = shutdown.changed() => return None,
                        result = frames.changed() => {
                            result.ok()?;
                            tokio::select! {
                                _ = shutdown.changed() => return None,
                                _ = tokio::time::sleep_until(next_frame) => {}
                            }
                            let frame = frames.borrow_and_update().packet.clone();
                            if frame.is_empty() {
                                continue;
                            }
                            next_frame = tokio::time::Instant::now() + FRAME_INTERVAL;
                            frame
                        }
                        _ = tokio::time::sleep(HEARTBEAT) => Bytes::from_static(&[0; 4]),
                    };
                    return Some((Ok::<_, Infallible>(packet), (frames, shutdown, next_frame, guard)));
                }
            },
        ))
    }

    /// Long-poll for the first frame newer than `after`. A viewer holds at
    /// most one pull, so at most one frame is ever in flight to it: a slow
    /// link gets fewer, fresher frames instead of a growing queue.
    pub(crate) fn pull(
        &mut self,
        page: Page,
        mut shutdown: watch::Receiver<bool>,
        after: u64,
        low: bool,
    ) -> impl Future<Output = Pull> + Send + 'static {
        let guard = (!low).then(|| FullGuard::new(&self.demand));
        let mut frames = self.receiver(page);
        let linger = frames.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PULL_LINGER).await;
            drop(linger);
        });
        async move {
            let _guard = guard;
            let deadline = tokio::time::sleep(PULL_WAIT);
            tokio::pin!(deadline);
            loop {
                if *shutdown.borrow() {
                    return Pull::Gone;
                }
                {
                    let frame = frames.borrow_and_update();
                    if frame.seq > after && !frame.packet.is_empty() {
                        return Pull::Frame(frame.clone());
                    }
                }
                tokio::select! {
                    _ = &mut deadline => return Pull::Unchanged,
                    _ = shutdown.changed() => return Pull::Gone,
                    changed = frames.changed() => if changed.is_err() {
                        return Pull::Gone;
                    },
                }
            }
        }
    }
}

async fn capture(
    page: Page,
    frames: Arc<watch::Sender<Frame>>,
    mut stopped: oneshot::Receiver<()>,
    demand: Arc<Demand>,
) {
    let mut profile = demand.profile();
    // Restart the screencast when the shared profile changes.
    while let Some(next) = capture_with(&page, &frames, &mut stopped, &demand, profile).await {
        let _ = tokio::time::timeout(CDP_BUDGET, page.execute(StopScreencastParams::default())).await;
        profile = next;
    }
    let _ = tokio::time::timeout(CDP_BUDGET, page.execute(StopScreencastParams::default())).await;
}

/// Runs one screencast; returns the profile to restart with, or `None` to end.
async fn capture_with(
    page: &Page,
    frames: &watch::Sender<Frame>,
    stopped: &mut oneshot::Receiver<()>,
    demand: &Demand,
    profile: Profile,
) -> Option<Profile> {
    let (quality, max_width, max_height) = profile.params();
    let stream = async {
        // Listen before starting so we keep the initial frame of a static page.
        let mut events = page.event_listener::<EventScreencastFrame>().await?;
        let visibility = page.event_listener::<EventScreencastVisibilityChanged>().await?;
        let params = StartScreencastParams::builder()
            .format(StartScreencastFormat::Jpeg)
            .quality(quality)
            .max_width(max_width)
            .max_height(max_height)
            .build();
        page.execute(params).await?;
        Ok::<_, chromiumoxide::error::CdpError>((events.next().await, events, visibility))
    };
    let (mut frame, mut events, visibility) = tokio::select! {
        _ = &mut *stopped => return None,
        _ = frames.closed() => return None,
        result = tokio::time::timeout(CDP_BUDGET, stream) => match result {
            Ok(Ok((Some(frame), events, visibility))) => (frame, events, visibility),
            _ => return None,
        },
    };
    let mut hidden = visibility.filter(|event| std::future::ready(!event.visible));
    let mut check = tokio::time::interval_at(tokio::time::Instant::now() + DEMAND_CHECK, DEMAND_CHECK);
    loop {
        // Chrome limits outstanding frames until they are acknowledged.
        // Acknowledgements depend only on capture, never on viewer speed.
        let ack = page.execute(ScreencastFrameAckParams::new(frame.session_id));
        if !matches!(tokio::time::timeout(CDP_BUDGET, ack).await, Ok(Ok(_))) {
            return None;
        }
        if let Some(packet) = packet(frame.data.as_ref()) {
            let seq = FRAME_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
            frames.send_replace(Frame { seq, low: profile == Profile::Low, packet });
        }
        loop {
            tokio::select! {
                _ = &mut *stopped => return None,
                _ = frames.closed() => return None,
                _ = hidden.next() => return None, // Use screenshots for background targets.
                _ = check.tick() => {
                    let want = demand.profile();
                    if want != profile {
                        return Some(want);
                    }
                }
                next = events.next() => match next {
                    Some(next) => {
                        frame = next;
                        break;
                    }
                    None => return None,
                }
            }
        }
    }
}

fn packet(encoded: &str) -> Option<Bytes> {
    if encoded.len() > MAX_FRAME_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let mut packet = vec![0; 4];
    base64::engine::general_purpose::STANDARD.decode_vec(encoded, &mut packet).ok()?;
    let len = packet.len() - 4;
    if len == 0 || len > MAX_FRAME_BYTES {
        return None;
    }
    packet[..4].copy_from_slice(&(len as u32).to_be_bytes());
    Some(Bytes::from(packet))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_is_low_only_without_full_viewers() {
        let demand = Arc::new(Demand::default());
        assert_eq!(demand.profile(), Profile::Low);
        let guard = FullGuard::new(&demand);
        assert_eq!(demand.profile(), Profile::Full);
        drop(guard);
        // A full viewer between pulls keeps full quality for the TTL.
        assert_eq!(demand.profile(), Profile::Full);
        *demand.last_full.lock().unwrap() = Some(Instant::now() - FULL_DEMAND_TTL - Duration::from_millis(1));
        assert_eq!(demand.profile(), Profile::Low);
    }

    #[test]
    fn low_profile_is_smaller_with_same_aspect_bounds() {
        let (fq, fw, fh) = Profile::Full.params();
        let (lq, lw, lh) = Profile::Low.params();
        assert!(lq < fq && lw < fw && lh < fh);
        assert_eq!(fw * lh, fh * lw);
    }

    #[test]
    fn packet_prefix_and_jpeg_slice() {
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8jpeg");
        let packet = packet(&encoded).unwrap();
        assert_eq!(&packet[..4], &6u32.to_be_bytes());
        let frame = Frame { seq: 1, low: false, packet };
        assert_eq!(&frame.jpeg()[..], b"\xff\xd8jpeg");
        assert!(super::packet("").is_none());
    }
}
