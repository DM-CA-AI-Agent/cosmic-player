// SPDX-License-Identifier: GPL-3.0-only

//! A GStreamer `playbin` which hands its picture over as frames to draw.

use futures::channel::mpsc::UnboundedSender;
use gst::prelude::*;
use gst_video::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_pbutils as gst_pbutils;
use gstreamer_video as gst_video;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SUSPICIOUS_AUDIO_GAP_DURATION: gst::ClockTime = gst::ClockTime::SECOND;

fn is_suspicious_audio_gap(duration: Option<gst::ClockTime>) -> bool {
    duration.is_some_and(|duration| duration >= SUSPICIOUS_AUDIO_GAP_DURATION)
}

fn suppress_suspicious_audio_gaps(audio_filter: &gst::Element) {
    let Some(src_pad) = audio_filter.static_pad("src") else {
        log::warn!("audio filter has no source pad; malformed audio gaps will not be suppressed");
        return;
    };

    let _ = src_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        let Some(event) = info.event() else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Gap(gap) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let (timestamp, duration) = gap.get();
        if !is_suspicious_audio_gap(duration) {
            return gst::PadProbeReturn::Ok;
        }

        // Some malformed MP4 edit lists cause streamsynchronizer to emit a
        // long GAP before almost every audio buffer. The next buffer's PTS is
        // still continuous, so forwarding those events makes audio sinks
        // repeatedly wait or resynchronise and produces choppy playback.
        log::debug!("suppressing audio GAP at {timestamp} with duration {duration:?}");
        drop(info.take_event());
        gst::PadProbeReturn::Handled
    });
}

pub enum VideoEvent {
    /// There is a new picture, or for sound alone, the position has moved on.
    Tick,
    EndOfStream,
    Error(String),
    MissingPlugin(gst::Message),
}

pub enum OpenError {
    /// A decoder has to be installed first.
    MissingPlugin(gst::Message),
    Other(String),
}

impl<T: std::fmt::Display> From<T> for OpenError {
    fn from(error: T) -> Self {
        Self::Other(error.to_string())
    }
}

/// A picture: `width * height` pixels of blue, green, red and alpha.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

fn picture(sample: &gst::Sample) -> Option<Picture> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
    let (width, height) = (info.width(), info.height());
    let row = width as usize * 4;
    let stride = usize::try_from(frame.plane_stride()[0]).ok()?;
    let data = frame.plane_data(0).ok()?;
    let mut bgra = Vec::with_capacity(row * height as usize);
    for line in data.chunks(stride).take(height as usize) {
        bgra.extend_from_slice(line.get(..row)?);
    }
    Some(Picture {
        width,
        height,
        bgra,
    })
}

struct Shared {
    alive: AtomicBool,
    /// A [`VideoEvent::Tick`] is on its way and has not been looked at.
    ticking: AtomicBool,
    sample: Mutex<Option<gst::Sample>>,
    /// The stream has been played to its end.
    ended: AtomicBool,
}

pub struct Video {
    pipeline: gst::Pipeline,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    has_video: bool,
    framerate: Option<f64>,
    duration: Duration,
    speed: f64,
}

pub fn positive_framerate(framerate: gst::Fraction) -> Option<f64> {
    if framerate.numer() <= 0 || framerate.denom() <= 0 {
        return None;
    }

    let fps = framerate.numer() as f64 / framerate.denom() as f64;
    fps.is_finite().then_some(fps)
}

impl Video {
    pub fn open(
        url: &url::Url,
        mute: bool,
        events: UnboundedSender<VideoEvent>,
    ) -> Result<Self, OpenError> {
        gst::init()?;

        let pipeline = gst::ElementFactory::make("playbin")
            .property("uri", url.as_str())
            .property("mute", mute)
            .build()?
            .downcast::<gst::Pipeline>()
            .map_err(|_| OpenError::Other("playbin is not a pipeline".into()))?;

        let video_bin = gst::parse::bin_from_description(
            "videoscale ! videoconvert ! videoflip method=automatic ! \
             appsink name=frames drop=true max-buffers=1 \
             caps=video/x-raw,format=BGRA,pixel-aspect-ratio=1/1",
            true,
        )?;
        let sink = video_bin
            .by_name("frames")
            .and_then(|sink| sink.downcast::<gst_app::AppSink>().ok())
            .ok_or_else(|| OpenError::Other("no appsink".into()))?;
        pipeline.set_property("video-sink", &video_bin);

        let audio_filter = gst::ElementFactory::make("scaletempo")
            .build()
            .or_else(|_| {
                log::warn!("scaletempo element not available; speed changes will affect pitch");
                gst::ElementFactory::make("identity").build()
            })?;
        suppress_suspicious_audio_gaps(&audio_filter);
        pipeline.set_property("audio-filter", &audio_filter);
        pipeline.connect("element-setup", false, |values| {
            let element = values.get(1)?.get::<gst::Element>().ok()?;
            if element
                .factory()
                .is_some_and(|factory| factory.name() == "souphttpsrc")
            {
                element.set_property(
                    "user-agent",
                    "Mozilla/5.0 (X11; Linux x86_64; rv:142.0) Gecko/20100101 Firefox/142.0",
                );
            }
            None
        });

        let bus = pipeline
            .bus()
            .ok_or_else(|| OpenError::Other("no message bus".into()))?;

        // Wait for the decoders to say what the media is.
        let started = pipeline
            .set_state(gst::State::Playing)
            .map_err(OpenError::from)
            .and_then(|_| {
                let (result, _, _) = pipeline.state(gst::ClockTime::from_seconds(5));
                result.map(|_| ()).map_err(OpenError::from)
            });
        if let Err(error) = started {
            let mut missing = None;
            while let Some(message) = bus.pop_filtered(&[gst::MessageType::Element]) {
                if let gst::MessageView::Element(element) = message.view()
                    && gst_pbutils::MissingPluginMessage::is(element)
                {
                    missing = Some(message);
                    break;
                }
            }
            let _ = pipeline.set_state(gst::State::Null);
            return Err(missing.map_or(error, OpenError::MissingPlugin));
        }

        let caps = sink.static_pad("sink").and_then(|pad| pad.current_caps());
        let has_video = caps.is_some();
        let framerate = caps
            .as_ref()
            .and_then(|caps| caps.structure(0))
            .and_then(|structure| structure.get::<gst::Fraction>("framerate").ok())
            .and_then(positive_framerate);
        let duration = pipeline
            .query_duration::<gst::ClockTime>()
            .map_or(Duration::ZERO, |duration| {
                Duration::from_nanos(duration.nseconds())
            });

        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            ticking: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            sample: Mutex::new(None),
        });
        let worker = thread::spawn({
            let (pipeline, sink, shared) = (pipeline.clone(), sink.clone(), shared.clone());
            move || watch(pipeline, sink, bus, shared, has_video, events)
        });

        Ok(Self {
            pipeline,
            shared,
            worker: Some(worker),
            has_video,
            framerate,
            duration,
            speed: 1.0,
        })
    }

    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }

    pub fn has_video(&self) -> bool {
        self.has_video
    }

    pub fn framerate(&self) -> Option<f64> {
        self.framerate
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// The newest picture, and permission for the next [`VideoEvent::Tick`].
    pub fn take_picture(&self) -> Option<Picture> {
        self.shared.ticking.store(false, Ordering::SeqCst);
        let sample = self.shared.sample.lock().ok()?.take()?;
        picture(&sample)
    }

    pub fn position(&self) -> Duration {
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map_or(Duration::ZERO, |position| {
                Duration::from_nanos(position.nseconds())
            })
    }

    pub fn paused(&self) -> bool {
        let (_, current, pending) = self.pipeline.state(gst::ClockTime::ZERO);
        match pending {
            gst::State::VoidPending => current == gst::State::Paused,
            pending => pending == gst::State::Paused,
        }
    }

    /// Playing again after the end starts over.
    pub fn set_paused(&self, paused: bool) {
        if !paused && self.shared.ended.load(Ordering::SeqCst) {
            self.seek(Duration::ZERO, true);
        }
        let state = if paused {
            gst::State::Paused
        } else {
            gst::State::Playing
        };
        if let Err(error) = self.pipeline.set_state(state) {
            log::warn!("failed to change state: {error}");
        }
    }

    pub fn volume(&self) -> f64 {
        self.pipeline.property("volume")
    }

    pub fn set_volume(&self, volume: f64) {
        self.pipeline.set_property("volume", volume);
    }

    pub fn muted(&self) -> bool {
        self.pipeline.property("mute")
    }

    pub fn set_muted(&self, muted: bool) {
        self.pipeline.set_property("mute", muted);
    }

    /// Jumps to `position`. An accurate seek is slower.
    pub fn seek(&self, position: Duration, accurate: bool) {
        let mut flags = gst::SeekFlags::FLUSH;
        if accurate {
            flags |= gst::SeekFlags::ACCURATE;
        }
        let position = gst::ClockTime::from_nseconds(position.as_nanos() as u64);
        self.shared.ended.store(false, Ordering::SeqCst);
        if let Err(error) = self.pipeline.seek(
            self.speed,
            flags,
            gst::SeekType::Set,
            position,
            gst::SeekType::Set,
            gst::ClockTime::NONE,
        ) {
            log::warn!("failed to seek: {error}");
        }
    }

    pub fn set_speed(&mut self, speed: f64) {
        let Some(position) = self.pipeline.query_position::<gst::ClockTime>() else {
            log::warn!("failed to set playback speed: no position");
            return;
        };
        match self.pipeline.seek(
            speed,
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            position,
            gst::SeekType::End,
            gst::ClockTime::ZERO,
        ) {
            Ok(()) => self.speed = speed,
            Err(error) => log::warn!("failed to set playback speed {speed}: {error}"),
        }
    }

    /// Shows the next frame and stays paused.
    pub fn step(&self) {
        self.set_paused(true);
        self.pipeline.send_event(gst::event::Step::new(
            gst::format::Buffers::from_u64(1),
            1.0,
            true,
            false,
        ));
    }

    /// The picture at `position`, for a thumbnail.
    pub fn picture_at(&self, position: Duration) -> Option<Picture> {
        self.set_paused(true);
        self.seek(position, true);
        // The worker collects the frames, so wait for it to have the one sought.
        let near = position.saturating_sub(Duration::from_secs(1));
        let near = gst::ClockTime::from_nseconds(near.as_nanos() as u64);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let sample = self.shared.sample.lock().ok()?.clone();
            let sought = sample
                .as_ref()
                .and_then(|sample| sample.buffer()?.pts())
                .is_some_and(|pts| pts >= near);
            // Failing that, any picture is better than none.
            if sought || Instant::now() >= deadline {
                return picture(&sample?);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.shared.alive.store(false, Ordering::SeqCst);
        if let Err(error) = self.pipeline.set_state(gst::State::Null) {
            log::warn!("failed to stop: {error}");
        }
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::warn!("the video thread panicked");
        }
    }
}

/// Collects frames and messages until the video is dropped.
fn watch(
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    bus: gst::Bus,
    shared: Arc<Shared>,
    has_video: bool,
    events: UnboundedSender<VideoEvent>,
) {
    let tick = || {
        if !shared.ticking.swap(true, Ordering::SeqCst) {
            let _ = events.unbounded_send(VideoEvent::Tick);
        }
    };
    // While paused, the same preroll frame is offered again and again.
    let mut last = None;
    while shared.alive.load(Ordering::SeqCst) {
        let playing = pipeline.state(gst::ClockTime::ZERO).1 == gst::State::Playing;
        let timeout = gst::ClockTime::from_mseconds(16);
        let sample = if playing {
            sink.try_pull_sample(timeout)
        } else {
            sink.try_pull_preroll(timeout)
        };
        let new = sample.filter(|sample| {
            let id = sample
                .buffer()
                .map(|buffer| (buffer.as_ptr() as usize, buffer.pts()));
            std::mem::replace(&mut last, id) != id
        });
        match new {
            Some(sample) => {
                if let Ok(mut slot) = shared.sample.lock() {
                    *slot = Some(sample);
                }
                tick();
            }
            None => {
                // The sink answers at once at the end of a stream.
                thread::sleep(Duration::from_millis(8));
                if !has_video && playing {
                    thread::sleep(Duration::from_millis(56));
                    tick();
                }
            }
        }

        while let Some(message) = bus.pop_filtered(&[
            gst::MessageType::Eos,
            gst::MessageType::Error,
            gst::MessageType::Element,
        ]) {
            let event = match message.view() {
                gst::MessageView::Eos(_) => {
                    shared.ended.store(true, Ordering::SeqCst);
                    Some(VideoEvent::EndOfStream)
                }
                gst::MessageView::Error(error) => {
                    Some(VideoEvent::Error(error.error().to_string()))
                }
                gst::MessageView::Element(element)
                    if gst_pbutils::MissingPluginMessage::is(element) =>
                {
                    Some(VideoEvent::MissingPlugin(message.clone()))
                }
                _ => None,
            };
            if let Some(event) = event {
                let _ = events.unbounded_send(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variable_framerate_uses_fallback() {
        assert_eq!(positive_framerate(gst::Fraction::new(0, 1)), None);
    }

    #[test]
    fn fixed_framerate_is_preserved() {
        assert_eq!(positive_framerate(gst::Fraction::new(30, 1)), Some(30.0));
    }

    #[test]
    fn only_long_audio_gaps_are_suspicious() {
        assert!(is_suspicious_audio_gap(Some(gst::ClockTime::SECOND)));
        assert!(!is_suspicious_audio_gap(Some(
            gst::ClockTime::from_mseconds(20)
        )));
        assert!(!is_suspicious_audio_gap(None));
    }
}
