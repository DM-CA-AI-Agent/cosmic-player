// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use cosmic_config::CosmicConfigEntry;
use cosmic_gpui::{
    Button, ButtonKind, CosmicTheme, MenuState, Slider, header_bar, icon_button, menu_bar, radius,
    resize_edges, rgba, window_frame,
};
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::prelude::*;
use gpui::{
    Action, App, AssetSource, Bounds, Context, Div, Entity, FocusHandle, Focusable, IntoElement,
    KeyBinding, MouseButton, ObjectFit, PathPromptOptions, QuitMode, RenderImage, ScrollDelta,
    ScrollEvent, SharedString, Stateful, Task, Window, WindowBounds, WindowDecorations,
    WindowOptions, actions, div, img, px, size, svg,
};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_pbutils as gst_pbutils;
use std::borrow::Cow;
use std::error::Error;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, process, thread};
use tokio::runtime::Handle;

use crate::config::{CONFIG_VERSION, Config, ConfigState, RepeatState};
use crate::project::ProjectNode;
use crate::video::{OpenError, Video, VideoEvent};

mod argparse;
mod config;
mod localize;
mod menu;
#[cfg(feature = "mpris-server")]
mod mpris;
mod project;
mod thumbnail;
mod video;
#[cfg(feature = "xdg-portal")]
mod xdg_portals;

const APP_ID: &str = "com.system76.CosmicPlayer";
/// The key context of the window.
const CONTEXT: &str = "Player";

static CONTROLS_TIMEOUT: Duration = Duration::new(2, 0);

const GST_PLAY_FLAG_VIDEO: i32 = 1 << 0;
const GST_PLAY_FLAG_AUDIO: i32 = 1 << 1;
const GST_PLAY_FLAG_TEXT: i32 = 1 << 2;

const SPEEDS: [f64; 7] = [0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.25];

actions!(
    player,
    [
        AbRepeat,
        Dismiss,
        FileClearRecents,
        FileClose,
        FileOpen,
        FolderClearRecents,
        FolderOpen,
        Fullscreen,
        NextFrame,
        PlayPause,
        PreviousFrame,
        Quit,
        SeekBackward,
        SeekForward,
    ]
);

#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = player, no_json)]
pub struct FileOpenRecent(pub usize);

#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = player, no_json)]
pub struct FolderClose(pub usize);

#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = player, no_json)]
pub struct FolderOpenRecent(pub usize);

fn bind_keys(cx: &mut App) {
    let context = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("f", Fullscreen, context),
        KeyBinding::new("alt-enter", Fullscreen, context),
        KeyBinding::new("space", PlayPause, context),
        KeyBinding::new("left", SeekBackward, context),
        KeyBinding::new("right", SeekForward, context),
        KeyBinding::new(".", NextFrame, context),
        KeyBinding::new(",", PreviousFrame, context),
        KeyBinding::new("a", AbRepeat, context),
        KeyBinding::new("escape", Dismiss, context),
    ]);
}

/// The icons this app brings with it.
struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let bytes: &[u8] = match path {
            "jump-backward" => {
                include_bytes!("../res/icons/hicolor/16x16/apps/jump-backward-10-symbolic.svg")
            }
            "jump-forward" => {
                include_bytes!("../res/icons/hicolor/16x16/apps/jump-forward-10-symbolic.svg")
            }
            "playback-speed" => {
                include_bytes!("../res/icons/hicolor/16x16/apps/playback-speed-symbolic.svg")
            }
            _ => return Ok(None),
        };
        Ok(Some(Cow::Borrowed(bytes)))
    }

    fn list(&self, _: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

#[derive(Clone)]
pub struct Flags {
    config: Config,
    config_state_handler: Option<cosmic_config::Config>,
    config_state: ConfigState,
    url_opt: Option<url::Url>,
    urls: Option<Vec<url::Url>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DropdownKind {
    Audio,
    Speed,
    Subtitle,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MprisMeta {
    url_opt: Option<url::Url>,
    album: String,
    album_art_opt: Option<url::Url>,
    album_artist: String,
    album_year_opt: Option<i32>,
    artists: Vec<String>,
    title: String,
    disc_number: i32,
    track_number: i32,
    duration_micros: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MprisState {
    fullscreen: bool,
    position_micros: i64,
    paused: bool,
    volume: f64,
    repeat_state: RepeatState,
}

#[derive(Clone, Debug)]
pub enum MprisEvent {
    Meta(Box<MprisMeta>),
    State(MprisState),
}

/// What other programs ask of the player, over MPRIS.
#[derive(Clone, Copy, Debug)]
pub enum Command {
    Next,
    Previous,
    Pause,
    Play,
    PlayPause,
    Repeat(RepeatState),
    Volume(f64),
}

#[derive(Clone, Debug)]
struct TextCode {
    id: Option<i32>,
    name: String,
}

/// A line of the sidebar.
struct Item {
    node: ProjectNode,
    indent: u16,
}

struct Player {
    flags: Flags,
    runtime: Handle,
    focus: FocusHandle,
    menu: Entity<MenuState>,
    album_art_opt: Option<tempfile::NamedTempFile>,
    controls: bool,
    controls_time: Instant,
    controls_hovered: bool,
    dropdown_opt: Option<DropdownKind>,
    mpris_meta: MprisMeta,
    mpris_state: MprisState,
    mpris_events: Option<tokio::sync::mpsc::UnboundedSender<MprisEvent>>,
    items: Vec<Item>,
    projects: Vec<(String, PathBuf)>,
    sidebar: bool,
    video_opt: Option<Video>,
    /// The picture on screen.
    picture: Option<Arc<RenderImage>>,
    /// Listens to the open video.
    _listening: Option<Task<()>>,
    position: f64,
    duration: f64,
    dragging: bool,
    paused_on_scrub: bool,
    audio_codes: Vec<String>,
    audio_tags: Vec<gst::TagList>,
    current_audio: i32,
    text_codes: Vec<TextCode>,
    current_text: Option<i32>,
    ab_repeat: Option<(Option<f64>, Option<f64>)>,
    playback_speed: f64,
    #[cfg(feature = "xdg-portal")]
    inhibit: tokio::sync::watch::Sender<bool>,
}

fn language_name(code: &str) -> Option<String> {
    let code_c = CString::new(code).ok()?;
    let name_c = unsafe {
        //TODO: export this in gstreamer_tag
        let name_ptr = gstreamer_tag::ffi::gst_tag_get_language_name(code_c.as_ptr());
        if name_ptr.is_null() {
            return None;
        }
        CStr::from_ptr(name_ptr)
    };
    let name = name_c.to_str().ok()?;
    Some(name.to_string())
}

impl Player {
    fn new(flags: Flags, runtime: Handle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let menu = cx.new(|_| MenuState::default());
        cx.observe(&menu, |_, _, cx| cx.notify()).detach();

        #[cfg(feature = "xdg-portal")]
        let inhibit = {
            let (tx, rx) = tokio::sync::watch::channel(false);
            drop(runtime.spawn(crate::xdg_portals::inhibit(rx)));
            tx
        };

        // Put the controls away once they are no longer in use.
        cx.spawn(async move |player, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let ticked = player.update(cx, |player, cx| {
                    if player.controls {
                        player.update_controls(player.dropdown_opt.is_some(), cx);
                    }
                });
                if ticked.is_err() {
                    break;
                }
            }
        })
        .detach();

        let mut player = Player {
            flags,
            runtime,
            focus: cx.focus_handle(),
            menu,
            album_art_opt: None,
            controls: true,
            controls_time: Instant::now(),
            controls_hovered: false,
            dropdown_opt: None,
            mpris_meta: MprisMeta::default(),
            mpris_state: MprisState::default(),
            mpris_events: None,
            items: Vec::new(),
            projects: Vec::new(),
            sidebar: false,
            video_opt: None,
            picture: None,
            _listening: None,
            position: 0.0,
            duration: 0.0,
            dragging: false,
            paused_on_scrub: false,
            audio_codes: Vec::new(),
            audio_tags: Vec::new(),
            current_audio: -1,
            text_codes: Vec::new(),
            current_text: None,
            ab_repeat: None,
            playback_speed: 1.0,
            #[cfg(feature = "xdg-portal")]
            inhibit,
        };
        window.focus(&player.focus, cx);
        player.serve_mpris(window, cx);
        player.follow_settings(cx);

        // TODO: This is kind of ugly and may be handled better in Arguments
        let maybe_path = player
            .flags
            .url_opt
            .as_ref()
            .and_then(|url| url.to_file_path().ok());
        match (player.flags.urls.take(), maybe_path) {
            (Some(urls), _) => player.load_multiple(urls, cx),
            (None, Some(path)) if path.is_dir() => {
                player.flags.url_opt = None;
                player.open_project(path);
            }
            _ => player.load(window, cx),
        }
        player
    }

    fn serve_mpris(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "mpris-server")]
        {
            let (commands, mut received) = mpsc::unbounded();
            let (events, event_receiver) = tokio::sync::mpsc::unbounded_channel();
            self.runtime.spawn(mpris::serve(commands, event_receiver));
            self.mpris_events = Some(events);
            cx.spawn_in(window, async move |player, cx| {
                while let Some(command) = received.next().await {
                    let done = player
                        .update_in(cx, |player, window, cx| player.command(command, window, cx));
                    if done.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    /// Takes up settings changed by others, such as another window of the player.
    fn follow_settings(&mut self, cx: &mut Context<Self>) {
        enum Changed {
            Config(Config),
            State(ConfigState),
        }
        let (sender, mut changes) = mpsc::unbounded();
        let watchers: Vec<Box<dyn std::any::Any>> = [
            cosmic_config::Config::new(APP_ID, CONFIG_VERSION)
                .ok()
                .and_then(|config| {
                    let sender = sender.clone();
                    let watcher = config.watch(move |config, _| {
                        let config = Config::get_entry(config).unwrap_or_else(|(_, config)| config);
                        let _ = sender.unbounded_send(Changed::Config(config));
                    });
                    Some(Box::new(watcher.ok()?) as Box<dyn std::any::Any>)
                }),
            cosmic_config::Config::new_state(APP_ID, CONFIG_VERSION)
                .ok()
                .and_then(|config| {
                    let watcher = config.watch(move |config, _| {
                        let state =
                            ConfigState::get_entry(config).unwrap_or_else(|(_, state)| state);
                        let _ = sender.unbounded_send(Changed::State(state));
                    });
                    Some(Box::new(watcher.ok()?) as Box<dyn std::any::Any>)
                }),
        ]
        .into_iter()
        .flatten()
        .collect();
        cx.spawn(async move |player, cx| {
            // The files are watched for as long as the watchers live.
            let _watchers = watchers;
            while let Some(changed) = changes.next().await {
                let done = player.update(cx, |player, cx| {
                    match changed {
                        Changed::Config(config) => {
                            if config != player.flags.config {
                                log::info!("update config");
                                CosmicTheme::set_mode(config.app_theme.mode(), cx);
                                player.flags.config = config;
                            }
                        }
                        Changed::State(state) => player.flags.config_state = state,
                    }
                    cx.notify();
                });
                if done.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            Command::Next => self.play_next(window, cx),
            Command::Previous => self.play_prev(window, cx),
            Command::Pause => self.set_playing(Some(false), cx),
            Command::Play => self.set_playing(Some(true), cx),
            Command::PlayPause => self.set_playing(None, cx),
            Command::Repeat(repeat) => self.set_repeat(repeat, cx),
            Command::Volume(volume) => self.set_volume(volume, cx),
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.album_art_opt = None;
        self._listening = None;
        self.video_opt = None;
        self.show_picture(None, cx);
        self.position = 0.0;
        self.duration = 0.0;
        self.dragging = false;
        self.audio_codes.clear();
        self.audio_tags.clear();
        self.current_audio = -1;
        self.text_codes.clear();
        self.current_text = None;
        self.update_mpris_meta();
        self.allow_idle();
        cx.notify();
    }

    fn show_picture(&mut self, picture: Option<Arc<RenderImage>>, cx: &mut Context<Self>) {
        if let Some(old) = std::mem::replace(&mut self.picture, picture) {
            cx.defer(move |cx| cx.drop_image(old, None));
        }
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(cx);

        let Some(url) = self.flags.url_opt.clone() else {
            return;
        };

        log::info!("Loading {}", url);

        // Add to recent files, ensuring only one entry
        self.flags.config_state.recent_files.retain(|x| x != &url);
        self.flags.config_state.recent_files.push_front(url.clone());
        self.flags.config_state.recent_files.truncate(10);
        self.save_config_state();
        self.reveal_current();

        let (events, mut received) = mpsc::unbounded();
        let video = match Video::open(&url, false, events) {
            Ok(video) => video,
            Err(OpenError::MissingPlugin(message)) => {
                self.install_plugin(message, window, cx);
                return;
            }
            Err(OpenError::Other(error)) => {
                log::warn!("failed to open {url}: {error}");
                return;
            }
        };

        self.duration = video.duration().as_secs_f64();
        let pipeline = video.pipeline().clone();
        self.video_opt = Some(video);

        let n_video = pipeline.property::<i32>("n-video");
        for i in 0..n_video {
            let tags: Option<gst::TagList> = pipeline.emit_by_name("get-video-tags", &[&i]);
            log::info!("video stream {i}: {tags:#?}");
        }

        let n_audio = pipeline.property::<i32>("n-audio");
        self.audio_codes = Vec::with_capacity(n_audio as usize);
        for i in 0..n_audio {
            let tags: Option<gst::TagList> = pipeline.emit_by_name("get-audio-tags", &[&i]);
            log::info!("audio stream {i}: {tags:#?}");
            let tags = tags.unwrap_or_default();
            self.audio_codes
                .push(if let Some(title) = tags.get::<gst::tags::Title>() {
                    title.get().to_string()
                } else if let Some(language_code) = tags.get::<gst::tags::LanguageCode>() {
                    let language_code = language_code.get();
                    language_name(language_code).unwrap_or_else(|| language_code.to_string())
                } else {
                    format!("Audio #{i}")
                });
            self.audio_tags.push(tags);
        }
        self.current_audio = pipeline.property::<i32>("current-audio");

        let n_text = pipeline.property::<i32>("n-text");
        self.text_codes = Vec::with_capacity(n_text as usize + 1);
        self.text_codes.push(TextCode {
            id: None,
            name: fl!("off"),
        });
        for i in 0..n_text {
            let tags: Option<gst::TagList> = pipeline.emit_by_name("get-text-tags", &[&i]);
            log::info!("text stream {i}: {tags:#?}");
            let tags = tags.unwrap_or_default();
            let name = if let Some(title) = tags.get::<gst::tags::Title>() {
                title.get().to_string()
            } else if let Some(language_code) = tags.get::<gst::tags::LanguageCode>() {
                let language_code = language_code.get();
                language_name(language_code).unwrap_or_else(|| language_code.to_string())
            } else {
                format!("Subtitle #{i}")
            };
            self.text_codes.push(TextCode { id: Some(i), name });
        }
        let current_text = pipeline.property::<i32>("current-text");
        self.current_text = (current_text >= 0).then_some(current_text);

        self._listening = Some(cx.spawn_in(window, async move |player, cx| {
            while let Some(event) = received.next().await {
                let done = player.update_in(cx, |player, window, cx| {
                    player.video_event(event, window, cx)
                });
                if done.is_err() {
                    break;
                }
            }
        }));

        self.inhibit_idle();
        self.update_flags();
        self.update_mpris_meta();
        if self.playback_speed != 1.0
            && let Some(video) = &mut self.video_opt
        {
            video.set_speed(self.playback_speed);
        }
        self.update_controls(true, cx);
    }

    fn video_event(&mut self, event: VideoEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            VideoEvent::Tick => self.tick(cx),
            VideoEvent::EndOfStream => self.end_of_stream(window, cx),
            VideoEvent::Error(error) => {
                log::warn!("playback error: {error}");
                self.allow_idle();
            }
            VideoEvent::MissingPlugin(message) => {
                if let Some(video) = &self.video_opt {
                    video.set_paused(true);
                }
                self.allow_idle();
                self.install_plugin(message, window, cx);
            }
        }
    }

    /// Takes the newest frame and follows the position.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let Some(video) = &self.video_opt else {
            return;
        };
        let picture = video.take_picture();
        if !self.dragging {
            self.position = video.position().as_secs_f64();

            if let Some((a, b)) = self.ab_repeat {
                let target_a = a.unwrap_or(0.0);
                let target_b = b.unwrap_or(self.duration);
                if self.position >= target_b {
                    video.seek(Duration::from_secs_f64(target_a), true);
                }
            }
        }
        if let Some(picture) = picture {
            let image = image::RgbaImage::from_raw(picture.width, picture.height, picture.bgra)
                .map(|buffer| Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])));
            self.show_picture(image, cx);
        }
        self.update_mpris_state();
        cx.notify();
    }

    fn end_of_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((a, _)) = self.ab_repeat {
            if let Some(video) = &self.video_opt {
                video.seek(Duration::from_secs_f64(a.unwrap_or(0.0)), true);
                video.set_paused(false);
            }
        } else if self.flags.config_state.player_state.repeat == RepeatState::Track {
            if let Some(video) = &self.video_opt {
                video.seek(Duration::ZERO, true);
                video.set_paused(false);
            }
        } else {
            self.play_next(window, cx);
        }
    }

    /// Nothing follows the current file.
    fn finished(&mut self) {
        log::info!("end of the playlist");
        if let Some(video) = &self.video_opt {
            video.set_paused(true);
        }
        self.allow_idle();
    }

    /// Where the open file is in the sidebar.
    fn current_item(&self) -> Option<usize> {
        let path = self.flags.url_opt.as_ref()?.to_file_path().ok()?;
        self.items.iter().position(
            |item| matches!(&item.node, ProjectNode::File { path: file, .. } if *file == path),
        )
    }

    fn play_item(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ProjectNode::File { path, .. }) = self.items.get(index).map(|item| &item.node)
        else {
            return;
        };
        match url::Url::from_file_path(path) {
            Ok(url) => self.load_url(url, window, cx),
            Err(()) => log::warn!("failed to convert {path:?} to url"),
        }
    }

    fn play_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // TODO: ProjectNode::File does not restrict file types to those supported
        // by GStreamer, so a file which cannot be played stops the playlist.
        let Some(current) = self.current_item() else {
            return self.finished();
        };
        let mut index = current + 1;
        while let Some(item) = self.items.get(index) {
            match &item.node {
                ProjectNode::File { .. } => return self.play_item(index, window, cx),
                ProjectNode::Folder { open: false, .. } => self.toggle_folder(index),
                ProjectNode::Folder { .. } => {}
            }
            index += 1;
        }
        self.finished();
    }

    fn play_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(video) = &self.video_opt else {
            return;
        };
        if video.position().as_secs_f64() > 3.0 {
            video.seek(Duration::ZERO, false);
            return;
        }
        let Some(current) = self.current_item() else {
            video.seek(Duration::ZERO, false);
            return;
        };
        let previous = self.items[..current]
            .iter()
            .rposition(|item| matches!(item.node, ProjectNode::File { .. }));
        match previous {
            Some(index) => self.play_item(index, window, cx),
            None => video.seek(Duration::ZERO, false),
        }
    }

    fn read_folder(path: &Path, indent: u16) -> Vec<Item> {
        let read_dir = match fs::read_dir(path) {
            Ok(ok) => ok,
            Err(err) => {
                log::error!("failed to read directory {:?}: {}", path, err);
                return Vec::new();
            }
        };

        let mut nodes = Vec::new();
        for entry_res in read_dir {
            let entry = match entry_res {
                Ok(ok) => ok,
                Err(err) => {
                    log::error!("failed to read entry in directory {:?}: {}", path, err);
                    continue;
                }
            };

            let entry_path = entry.path();
            match ProjectNode::new(&entry_path) {
                Ok(node) => nodes.push(node),
                Err(err) => {
                    log::error!(
                        "failed to open directory {:?} entry {:?}: {}",
                        path,
                        entry_path,
                        err
                    );
                }
            }
        }

        nodes.sort();

        nodes
            .into_iter()
            .map(|node| Item { node, indent })
            .collect()
    }

    /// Opens or closes the folder on line `index` of the sidebar.
    fn toggle_folder(&mut self, index: usize) {
        let Some(item) = self.items.get_mut(index) else {
            return;
        };
        let indent = item.indent;
        let ProjectNode::Folder { path, open, .. } = &mut item.node else {
            return;
        };
        *open = !*open;
        if *open {
            let children = Self::read_folder(path, indent + 1);
            self.items.splice(index + 1..index + 1, children);
        } else {
            let end = self.items[index + 1..]
                .iter()
                .position(|item| item.indent <= indent)
                .map_or(self.items.len(), |end| index + 1 + end);
            self.items.drain(index + 1..end);
        }
    }

    /// Opens the folders around the current file, so that it can be seen.
    fn reveal_current(&mut self) {
        let Some(current) = self
            .flags
            .url_opt
            .as_ref()
            .and_then(|url| url.to_file_path().ok())
        else {
            return;
        };
        while let Some(index) = self.items.iter().position(|item| {
            matches!(&item.node, ProjectNode::Folder { path, open: false, .. }
                if current.starts_with(path))
        }) {
            self.toggle_folder(index);
        }
    }

    fn open_project(&mut self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        let (name, path) = match ProjectNode::new(path) {
            Ok(ProjectNode::Folder { name, path, .. }) => (name, path),
            Ok(_) => {
                log::error!("failed to open project {:?}: not a directory", path);
                return;
            }
            Err(err) => {
                log::error!("failed to open project {:?}: {}", path, err);
                return;
            }
        };

        // Open the sidebar
        self.sidebar = true;
        if self.projects.iter().any(|(_, open)| *open == path) {
            return;
        }

        // Save the absolute path
        self.projects.push((name.clone(), path.clone()));

        // Add to recent projects, ensuring only one entry
        self.flags
            .config_state
            .recent_projects
            .retain(|x| x != &path);
        self.flags
            .config_state
            .recent_projects
            .push_front(path.clone());
        self.flags.config_state.recent_projects.truncate(10);
        self.save_config_state();

        self.items.push(Item {
            node: ProjectNode::Folder {
                name,
                path,
                open: false,
                root: true,
            },
            indent: 0,
        });
        self.toggle_folder(self.items.len() - 1);
    }

    fn close_project(&mut self, project: usize) {
        if project >= self.projects.len() {
            return;
        }
        let (_, closed) = self.projects.remove(project);
        let Some(start) = self.items.iter().position(|item| {
            matches!(&item.node, ProjectNode::Folder { path, root: true, .. } if *path == closed)
        }) else {
            return;
        };
        let end = self.items[start + 1..]
            .iter()
            .position(|item| item.indent == 0)
            .map_or(self.items.len(), |end| start + 1 + end);
        self.items.drain(start..end);
    }

    fn add_file_to_project(&mut self, path: impl AsRef<Path>) {
        match ProjectNode::new(path.as_ref()) {
            Ok(node @ ProjectNode::File { .. }) => self.items.push(Item { node, indent: 0 }),
            Ok(_) => log::error!(
                "failed to open project: expected {} to be a file path",
                path.as_ref().display()
            ),
            Err(e) => log::error!("failed to open project {} {}", path.as_ref().display(), e),
        }
    }

    fn load_multiple(&mut self, urls: Vec<url::Url>, cx: &mut Context<Self>) {
        log::trace!("Loading multiple URLs: {urls:?}");
        let paths = urls.into_iter().flat_map(|url| url.to_file_path());

        for path in paths {
            if path.is_file() {
                log::trace!("Appending file to playlist: {}", path.display());
                self.add_file_to_project(path);
            } else if path.is_dir() {
                log::trace!("Appending directory to playlist: {}", path.display());
                self.open_project(path);
            } else {
                log::warn!(
                    "Tried to add unsupported path to playlist: {}",
                    path.display()
                );
            }
        }

        self.sidebar = true;
        cx.notify();
    }

    fn load_url(&mut self, url: url::Url, window: &mut Window, cx: &mut Context<Self>) {
        self.flags.url_opt = Some(url);
        self.ab_repeat = None;
        self.load(window, cx);
    }

    /// Asks for a media file or a folder with the desktop's file chooser.
    fn choose(&mut self, folder: bool, window: &mut Window, cx: &mut Context<Self>) {
        let title = if folder {
            fl!("open-media-folder")
        } else {
            fl!("open-media")
        };
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: Some(title.into()),
        });
        cx.spawn_in(window, async move |player, cx| {
            let path = match chosen.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(err)) => {
                    log::warn!("failed to open a file chooser: {err:#}");
                    None
                }
            };
            let Some(path) = path else {
                return;
            };
            let _ = player.update_in(cx, |player, window, cx| {
                if folder {
                    player.open_project(path);
                } else {
                    match url::Url::from_file_path(&path) {
                        Ok(url) => player.load_url(url, window, cx),
                        Err(()) => log::warn!("unsupported path {path:?}"),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_config_state(&mut self) {
        if let Some(ref config_state_handler) = self.flags.config_state_handler
            && let Err(err) = self.flags.config_state.write_entry(config_state_handler)
        {
            log::error!("failed to save config_state: {}", err);
        }
    }

    fn update_controls(&mut self, in_use: bool, cx: &mut Context<Self>) {
        let shown = self.controls;
        if in_use
            || self.controls_hovered
            || self.menu.read(cx).is_open()
            || !self.video_opt.as_ref().is_some_and(Video::has_video)
        {
            self.controls = true;
            self.controls_time = Instant::now();
        } else if self.controls && self.controls_time.elapsed() > CONTROLS_TIMEOUT {
            self.controls = false;
            // The pointer goes with the controls, and moving it brings both back.
            cx.hide_cursor_until_mouse_moves();
        }
        if shown != self.controls {
            cx.notify();
        }
        self.update_mpris_state();
    }

    fn update_flags(&mut self) {
        let Some(video) = &self.video_opt else {
            return;
        };
        let pipeline = video.pipeline();
        let flags_value = pipeline.property_value("flags");
        let Some(flags) = flags_value
            .transform::<i32>()
            .ok()
            .and_then(|flags| flags.get::<i32>().ok())
        else {
            log::warn!("failed to get flags as int");
            return;
        };
        let mut flags = flags | GST_PLAY_FLAG_VIDEO | GST_PLAY_FLAG_AUDIO;
        if self.current_text.is_some() {
            flags |= GST_PLAY_FLAG_TEXT;
        } else {
            flags &= !GST_PLAY_FLAG_TEXT;
        }
        match gst::glib::Value::from(flags).transform_with_type(flags_value.type_()) {
            Ok(value) => pipeline.set_property_from_value("flags", &value),
            Err(err) => log::warn!("failed to transform int to flags: {err}"),
        }
    }

    /// Asks the desktop to install what is needed to play, then tries again.
    fn install_plugin(
        &mut self,
        element: gst::Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let installed = self.runtime.spawn_blocking(move || {
                            match gst_pbutils::MissingPluginMessage::parse(&element) {
                                Ok(missing_plugin) => {
                                    let mut install_ctx = gst_pbutils::InstallPluginsContext::new();
                                    install_ctx
                                        .set_desktop_id(&format!("{}.desktop", APP_ID));
                                    let install_detail = missing_plugin.installer_detail();
                                    loop {
                                        // Wait for any prior installations to finish
                                        while gst_pbutils::missing_plugins::install_plugins_installation_in_progress() {
                                            thread::sleep(Duration::from_millis(250));
                                        }

                                        println!("installing plugins: {}", install_detail);
                                        let status = gst_pbutils::missing_plugins::install_plugins_sync(
                                            &[&install_detail],
                                            Some(&install_ctx),
                                        );
                                        //TODO: why does the sync function return with install-in-progress?
                                        log::info!("plugin install status: {}", status);

                                        match status {
                                            gst_pbutils::InstallPluginsReturn::InstallInProgress => {
                                                // Try again until completed
                                                continue;
                                            },
                                            gst_pbutils::InstallPluginsReturn::Success => {
                                                // Update registry and reload video
                                                log::info!(
                                                    "gstreamer registry update: {:?}",
                                                    gst::Registry::update()
                                                );
                                                return true;
                                            },
                                            _ => {
                                                log::warn!("failed to install plugins: {status}");
                                                break;
                                            }
                                        }
                                    }

                                }
                                Err(err) => {
                                    log::warn!("failed to parse missing plugin message: {err}");
                                }
                            }
            false
        });
        cx.spawn_in(window, async move |player, cx| {
            if installed.await.unwrap_or(false) {
                let _ = player.update_in(cx, |player, window, cx| player.load(window, cx));
            }
        })
        .detach();
    }

    fn update_mpris_meta(&mut self) {
        let mut new = MprisMeta {
            //TODO: clear url_opt when file is closed
            url_opt: self.flags.url_opt.clone(),
            duration_micros: (self.duration * 1_000_000.0) as i64,
            ..Default::default()
        };
        //TODO: use any other stream tags?
        if let Some(tags) = self.audio_tags.first() {
            log::info!("{:#?}", tags);
            if let Some(tag) = tags.get::<gst::tags::Album>() {
                new.album = tag.get().into();
            }
            if let Some(tag) = tags.get::<gst::tags::AlbumArtist>() {
                new.album_artist = tag.get().into();
            }
            if let Some(tag) = tags.get::<gst::tags::DateTime>() {
                new.album_year_opt = Some(tag.get().year());
            }
            if let Some(tag) = tags.get::<gst::tags::Artist>() {
                //TODO: how are multiple artists handled by gstreamer?
                new.artists = vec![tag.get().into()];
            }
            if let Some(tag) = tags.get::<gst::tags::Title>() {
                new.title = tag.get().into();
            }
            /*TODO: no gstreamer tag
            if let Some(tag) = tags.get::<gst::tags::DiscNumber>() {
                new.disc_number = tag.get();
            }
            */
            if let Some(tag) = tags.get::<gst::tags::TrackNumber>() {
                new.track_number = tag.get() as i32;
            }
            if self.album_art_opt.is_none() {
                //TODO: run in thread or async to avoid blocking UI?
                if let Some(tag) = tags.get::<gst::tags::Image>() {
                    let sample = tag.get();
                    if let Some(buffer) = sample.buffer() {
                        match buffer.map_readable() {
                            Ok(buffer_map) => match image::guess_format(&buffer_map) {
                                Ok(format) => {
                                    let suffix = format
                                        .extensions_str()
                                        .first()
                                        .map(|extension| format!(".{extension}"))
                                        .unwrap_or_default();
                                    match tempfile::Builder::new()
                                        .prefix(&format!("cosmic-player.pid{}.", process::id()))
                                        .suffix(&suffix)
                                        .tempfile()
                                    {
                                        Ok(album_art) => {
                                            match fs::write(album_art.path(), &*buffer_map) {
                                                Ok(()) => self.album_art_opt = Some(album_art),
                                                Err(err) => {
                                                    log::warn!(
                                                        "failed to write temporary image: {}",
                                                        err
                                                    );
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            log::warn!("failed to create temporary image: {}", err);
                                        }
                                    }
                                }
                                Err(err) => {
                                    log::warn!("failed to recognize image format: {}", err);
                                }
                            },
                            Err(err) => {
                                log::warn!("failed to map image buffer: {}", err);
                            }
                        }
                    }
                }
            }
            if let Some(album_art) = &self.album_art_opt {
                new.album_art_opt = url::Url::from_file_path(album_art.path()).ok();
            }
        }
        if let Some(events) = &self.mpris_events
            && new != self.mpris_meta
        {
            let _ = events.send(MprisEvent::Meta(Box::new(new.clone())));
        }
        self.mpris_meta = new;
    }

    fn update_mpris_state(&mut self) {
        let Some(events) = &self.mpris_events else {
            return;
        };
        let mut new = MprisState {
            fullscreen: self.mpris_state.fullscreen,
            position_micros: (self.position * 1_000_000.0) as i64,
            paused: true,
            volume: 0.0,
            repeat_state: RepeatState::Disabled,
        };
        if let Some(video) = &self.video_opt {
            new.paused = video.paused();
            new.volume = video.volume();
            new.repeat_state = self.flags.config_state.player_state.repeat;
        }
        if new != self.mpris_state {
            self.mpris_state = new.clone();
            let _ = events.send(MprisEvent::State(new));
        }
    }

    /// Allow screen to dim or turn off if there is no input from the user.
    ///
    /// Basically, undo [`Self::inhibit_idle`].
    fn allow_idle(&self) {
        #[cfg(feature = "xdg-portal")]
        let _ = self.inhibit.send(false);
    }

    /// Prevent screen from dimming or turning off if there is no keyboard/mouse input.
    fn inhibit_idle(&self) {
        #[cfg(feature = "xdg-portal")]
        let _ = self.inhibit.send(true);
    }

    /// Plays or pauses, or with `None`, changes between the two.
    fn set_playing(&mut self, playing: Option<bool>, cx: &mut Context<Self>) {
        //TODO: cleanest way to close dropdowns
        self.dropdown_opt = None;
        if let Some(video) = &self.video_opt {
            let pause = playing.map_or_else(|| !video.paused(), |playing| !playing);
            video.set_paused(pause);
            self.update_controls(true, cx);
            if pause {
                self.allow_idle();
            } else {
                self.inhibit_idle();
            }
        }
        cx.notify();
    }

    fn set_repeat(&mut self, repeat: RepeatState, cx: &mut Context<Self>) {
        self.flags.config_state.player_state.repeat = repeat;
        self.save_config_state();
        self.update_controls(true, cx);
        cx.notify();
    }

    fn set_volume(&mut self, volume: f64, cx: &mut Context<Self>) {
        if let Some(video) = &self.video_opt
            && (0.0..=1.0).contains(&volume)
        {
            video.set_volume(volume);
            video.set_muted(false);
            self.update_controls(true, cx);
        }
        cx.notify();
    }

    /// Follows the position slider while it is dragged.
    fn scrub(&mut self, position: f64, cx: &mut Context<Self>) {
        self.dropdown_opt = None;
        if let Some(video) = &self.video_opt {
            if !self.dragging {
                self.paused_on_scrub = video.paused();
            }
            self.dragging = true;
            self.position = position;
            video.set_paused(true);
            let target = Duration::try_from_secs_f64(position).unwrap_or_default();
            video.seek(target, true);
            self.update_controls(true, cx);
        }
        cx.notify();
    }

    fn scrub_end(&mut self, cx: &mut Context<Self>) {
        if let Some(video) = &self.video_opt
            && std::mem::take(&mut self.dragging)
        {
            let target = Duration::try_from_secs_f64(self.position).unwrap_or_default();
            video.seek(target, true);
            video.set_paused(self.paused_on_scrub);
            self.update_controls(true, cx);
        }
        cx.notify();
    }

    fn seek_relative(&mut self, seconds: f64, cx: &mut Context<Self>) {
        if let Some(video) = &self.video_opt {
            self.position = (video.position().as_secs_f64() + seconds).clamp(0.0, self.duration);
            let target = Duration::try_from_secs_f64(self.position).unwrap_or_default();
            video.seek(target, true);
            self.update_controls(true, cx);
        }
        cx.notify();
    }

    fn next_frame(&mut self, cx: &mut Context<Self>) {
        if let Some(video) = &self.video_opt
            && video.has_video()
        {
            video.step();
            let frame = 1.0 / video.framerate().unwrap_or(30.0);
            self.position = (video.position().as_secs_f64() + frame).clamp(0.0, self.duration);
            self.update_controls(true, cx);
        }
        cx.notify();
    }

    fn previous_frame(&mut self, cx: &mut Context<Self>) {
        if let Some(video) = &self.video_opt
            && video.has_video()
        {
            // TODO: Improve Accuracy.
            video.set_paused(true);
            let frame = Duration::from_secs_f64(1.0 / video.framerate().unwrap_or(30.0));
            let target = video
                .position()
                .saturating_sub(frame + Duration::from_millis(1));
            self.position = target.as_secs_f64().clamp(0.0, self.duration);
            video.seek(target, true);
            self.update_controls(true, cx);
        }
        cx.notify();
    }

    fn step_ab_repeat(&mut self, cx: &mut Context<Self>) {
        if let Some(current) = self.video_opt.as_ref().map(|v| v.position().as_secs_f64()) {
            self.ab_repeat = match self.ab_repeat {
                None => Some((Some(current), None)),
                Some((a, None)) => Some((a, Some(current))),
                Some(_) => None,
            };
            self.update_controls(true, cx);
        }
        cx.notify();
    }

    fn set_speed(&mut self, speed: f64, cx: &mut Context<Self>) {
        self.playback_speed = speed;
        self.dropdown_opt = None;
        if let Some(video) = &mut self.video_opt {
            video.set_speed(speed);
        }
        self.update_controls(true, cx);
        cx.notify();
    }

    fn set_audio(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Ok(code) = i32::try_from(index)
            && let Some(video) = &self.video_opt
        {
            let pipeline = video.pipeline();
            pipeline.set_property("current-audio", code);
            self.current_audio = pipeline.property("current-audio");
        }
        cx.notify();
    }

    fn set_text(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(text_code) = self.text_codes.get(index) {
            if let Some(id) = text_code.id {
                if let Some(video) = &self.video_opt {
                    let pipeline = video.pipeline();
                    pipeline.set_property("current-text", id);
                    self.current_text = Some(pipeline.property("current-text"));
                }
            } else {
                self.current_text = None;
            }
            self.update_flags();
        }
        cx.notify();
    }

    fn toggle_dropdown(&mut self, kind: DropdownKind, cx: &mut Context<Self>) {
        if self.dropdown_opt.take() != Some(kind) {
            self.dropdown_opt = Some(kind);
        }
        cx.notify();
    }

    fn scrolled(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let Some(video) = &self.video_opt else {
            return;
        };
        let (x, y) = match event.delta {
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
            ScrollDelta::Lines(delta) | ScrollDelta::Pages(delta) => (delta.x, delta.y),
        };
        // Up or right is louder.
        let step = |amount: f32| {
            if amount == 0.0 {
                0.0
            } else {
                f64::from(amount.signum()) * 0.0125
            }
        };
        let volume = video.volume() + step(y) - step(x);
        self.set_volume(volume, cx);
    }
}

fn format_time(seconds: f64) -> String {
    let time = seconds.max(0.0).floor() as i64;
    let seconds = time % 60;
    let minutes = (time / 60) % 60;
    let hours = (time / 60) / 60;
    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

impl Player {
    fn header(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let has_video = self.video_opt.as_ref().is_some_and(Video::has_video);
        let menus = menu::menus(
            &self.flags.config_state,
            &self.projects,
            &self.ab_repeat,
            has_video,
        );
        let sidebar = icon_button("sidebar", "navbar-open-symbolic", "≡", cx).on_click(
            cx.listener(|player, _, _, cx| {
                player.sidebar = !player.sidebar;
                cx.notify();
            }),
        );
        let start = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(sidebar)
            .child(menu_bar(&self.menu, menus, window, cx));
        header_bar(fl!("xdg-name"), start, div(), window, cx)
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = CosmicTheme::get(cx);
        let component = &theme.background(false).component;
        let (base, hover) = (rgba(component.base), rgba(component.hover));
        let selected = rgba(component.selected);
        let accent = rgba(theme.accent_text_color());
        let on = rgba(component.on);
        let corner = radius(theme.radius_s());
        let current = self.current_item();
        let row = |id: usize, indent: u16| {
            div()
                .id(("item", id))
                .tab_index(0)
                .flex()
                .flex_none()
                .items_center()
                .gap(px(8.0))
                .h(px(32.0))
                .pr(px(8.0))
                .pl(px(8.0 + f32::from(indent) * 16.0))
                .rounded(corner)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
        };
        // The first line opens another folder.
        let open = row(0, 0)
            .child(cosmic_gpui::symbol("folder-open-symbolic", "+", on))
            .child(fl!("open-folder"))
            .on_click(cx.listener(|player, _, window, cx| player.choose(true, window, cx)));
        let items = self.items.iter().enumerate().map(|(index, item)| {
            let mark = match &item.node {
                ProjectNode::Folder { open: true, .. } => {
                    cosmic_gpui::symbol("go-down-symbolic", "⌄", on)
                }
                ProjectNode::Folder { .. } => cosmic_gpui::symbol("go-next-symbolic", "›", on),
                ProjectNode::File { .. } => div().w(px(16.0)).flex_none().into_any_element(),
            };
            row(index + 1, item.indent)
                .when(current == Some(index), |row| {
                    row.bg(selected).text_color(accent)
                })
                .child(mark)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child(item.node.name().to_string()),
                )
                .on_click(cx.listener(move |player, _, window, cx| {
                    match player.items.get(index).map(|item| &item.node) {
                        Some(ProjectNode::Folder { .. }) => player.toggle_folder(index),
                        _ => player.play_item(index, window, cx),
                    }
                    cx.notify();
                }))
        });
        div()
            .id("sidebar")
            .flex()
            .flex_col()
            .flex_none()
            .w(px(240.0))
            .m(px(8.0))
            .p(px(4.0))
            .rounded(radius(theme.radius_m()))
            .bg(base)
            .text_color(on)
            .overflow_y_scroll()
            .child(open)
            .children(items)
    }

    /// Nothing is open.
    fn empty(&self, cx: &mut Context<Self>) -> Div {
        let color = rgba(CosmicTheme::get(cx).background(false).on);
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(24.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .children(
                        cosmic_gpui::lookup_icon("folder-symbolic")
                            .map(|path| cosmic_gpui::icon(path, px(64.0), color)),
                    )
                    .child(fl!("no-video-or-audio-file-open")),
            )
            .child(
                Button::new("open-file", fl!("open-file"))
                    .kind(ButtonKind::Suggested)
                    .on_click(
                        cx.listener(|player, _, window, cx| player.choose(false, window, cx)),
                    ),
            )
    }

    /// What is shown for sound alone.
    fn cover(&self, cx: &mut Context<Self>) -> Div {
        let color = rgba(CosmicTheme::get(cx).background(false).on);
        let meta = &self.mpris_meta;
        let art = match &self.album_art_opt {
            Some(art) => Some(
                img(art.path().to_path_buf())
                    .size(px(256.0))
                    .object_fit(ObjectFit::ScaleDown)
                    .into_any_element(),
            ),
            None => cosmic_gpui::lookup_icon("audio-x-generic-symbolic")
                .map(|path| cosmic_gpui::icon(path, px(256.0), color)),
        };
        let title = if meta.title.is_empty() {
            fl!("untitled")
        } else {
            meta.title.clone()
        };
        let artists = if meta.artists.is_empty() {
            vec![fl!("unknown-author")]
        } else {
            meta.artists.clone()
        };
        let album = (!meta.album.is_empty()).then(|| fl!("album", album = meta.album.as_str()));
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            // Keeps clear of the controls.
            .pb(px(56.0))
            .children(art)
            .child(cosmic_gpui::title4(title))
            .children(artists)
            .children(album)
            .children(meta.album_year_opt.map(|year| year.to_string()))
    }

    fn volume_icon(&self) -> (&'static str, &'static str) {
        let (muted, volume) = self
            .video_opt
            .as_ref()
            .map_or((false, 1.0), |video| (video.muted(), video.volume()));
        if muted {
            ("audio-volume-muted-symbolic", "🔇")
        } else if volume >= 2.0 / 3.0 {
            ("audio-volume-high-symbolic", "🔊")
        } else if volume >= 1.0 / 3.0 {
            ("audio-volume-medium-symbolic", "🔉")
        } else {
            ("audio-volume-low-symbolic", "🔈")
        }
    }

    /// The panel above the controls.
    fn dropdown(&self, kind: DropdownKind, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = CosmicTheme::get(cx);
        let component = &theme.background(false).component;
        let hover = rgba(component.hover);
        let accent = rgba(theme.accent_text_color());
        let (base, on) = (rgba(component.base), rgba(component.on));
        let divider = rgba(component.divider);
        let corner = radius(theme.radius_s());
        let choice = move |group: &'static str, index: usize, label: String, active: bool| {
            div()
                .id((group, index))
                .tab_index(0)
                .flex()
                .flex_none()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(6.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .when(active, |row| {
                    row.text_color(accent).font_weight(gpui::FontWeight::BOLD)
                })
                .child(div().w(px(16.0)).flex_none().when(active, |mark| {
                    mark.child(cosmic_gpui::symbol("object-select-symbolic", "✓", accent))
                }))
                .child(div().min_w_0().truncate().child(label))
        };
        let panel = div()
            .id("dropdown")
            .flex()
            .flex_col()
            .w(px(240.0))
            .max_h(px(320.0))
            .py(px(4.0))
            .rounded(corner)
            .border_1()
            .border_color(divider)
            .bg(base)
            .text_color(on)
            .overflow_y_scroll()
            .occlude();
        match kind {
            DropdownKind::Audio => {
                let volume = self.video_opt.as_ref().map_or(0.0, Video::volume);
                let (name, fallback) = self.volume_icon();
                let player = cx.weak_entity();
                panel.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .child(
                            icon_button("mute", name, fallback, cx).on_click(cx.listener(
                                |player, _, _, cx| {
                                    if let Some(video) = &player.video_opt {
                                        video.set_muted(!video.muted());
                                        player.update_controls(true, cx);
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                        .child(Slider::new("volume", volume as f32).on_change(
                            move |value, _, cx| {
                                let _ = player.update(cx, |player, cx| {
                                    player.set_volume(f64::from(value), cx)
                                });
                            },
                        )),
                )
            }
            DropdownKind::Speed => {
                panel.children(SPEEDS.iter().enumerate().map(|(index, &speed)| {
                    let label = format!("{speed:.2}");
                    let label = label.trim_end_matches('0').trim_end_matches('.');
                    let active = (self.playback_speed - speed).abs() < 0.01;
                    choice("speed", index, format!("{label}x"), active)
                        .on_click(cx.listener(move |player, _, _, cx| player.set_speed(speed, cx)))
                }))
            }
            DropdownKind::Subtitle => {
                let heading = |text: String| cosmic_gpui::heading(text).px(px(12.0)).py(px(6.0));
                let mut panel = panel;
                if !self.audio_codes.is_empty() {
                    panel = panel.child(heading(fl!("audio"))).children(
                        self.audio_codes.iter().enumerate().map(|(index, name)| {
                            let active = usize::try_from(self.current_audio) == Ok(index);
                            choice("audio", index, name.clone(), active).on_click(
                                cx.listener(move |player, _, _, cx| player.set_audio(index, cx)),
                            )
                        }),
                    );
                }
                if !self.text_codes.is_empty() {
                    panel = panel.child(heading(fl!("subtitles"))).children(
                        self.text_codes.iter().enumerate().map(|(index, code)| {
                            let active = code.id == self.current_text;
                            choice("text", index, code.name.clone(), active).on_click(
                                cx.listener(move |player, _, _, cx| player.set_text(index, cx)),
                            )
                        }),
                    );
                }
                panel
            }
        }
    }

    fn controls(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = CosmicTheme::get(cx);
        let base = rgba(theme.background(false).base);
        let on = rgba(theme.background(false).on);
        let hover = rgba(theme.text_button.hover);
        let corner = radius(theme.radius_xl());
        // A button showing one of this app's own icons.
        let own = |id: &'static str, path: &'static str| {
            div()
                .id(id)
                .tab_index(0)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded(corner)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(svg().path(path).size(px(16.0)).text_color(on))
        };
        let has_video = self.video_opt.as_ref().is_none_or(Video::has_video);
        let paused = self.video_opt.as_ref().is_none_or(Video::paused);
        let condensed = window.viewport_size().width < px(600.0);

        let back = if has_video {
            own("back", "jump-backward")
                .on_click(cx.listener(|player, _, _, cx| player.seek_relative(-10.0, cx)))
        } else {
            icon_button("back", "media-skip-backward-symbolic", "⏮", cx)
                .on_click(cx.listener(|player, _, window, cx| player.play_prev(window, cx)))
        };
        let play = if paused {
            icon_button("play", "media-playback-start-symbolic", "▶", cx)
        } else {
            icon_button("play", "media-playback-pause-symbolic", "⏸", cx)
        }
        .on_click(cx.listener(|player, _, _, cx| player.set_playing(None, cx)));
        let forward = if has_video {
            own("forward", "jump-forward")
                .on_click(cx.listener(|player, _, _, cx| player.seek_relative(10.0, cx)))
        } else {
            icon_button("forward", "media-skip-forward-symbolic", "⏭", cx)
                .on_click(cx.listener(|player, _, window, cx| player.play_next(window, cx)))
        };
        let repeat = self.flags.config_state.player_state.repeat;
        let (repeat_icon, repeat_text, next_repeat) = match repeat {
            RepeatState::Disabled => ("media-playlist-no-repeat-symbolic", "⇥", RepeatState::Track),
            RepeatState::Track => (
                "media-playlist-repeat-song-symbolic",
                "⟳",
                RepeatState::Disabled,
            ),
        };
        let repeat = icon_button("repeat", repeat_icon, repeat_text, cx)
            .on_click(cx.listener(move |player, _, _, cx| player.set_repeat(next_repeat, cx)));

        let timeline = |cx: &mut Context<Self>| {
            let change = cx.weak_entity();
            let release = cx.weak_entity();
            let duration = self.duration;
            let fraction = if duration > 0.0 {
                (self.position / duration) as f32
            } else {
                0.0
            };
            let time = |seconds: f64| {
                div()
                    .flex_none()
                    .font_family("monospace")
                    .child(format_time(seconds))
            };
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap(px(8.0))
                .child(time(self.position))
                .child(
                    Slider::new("position", fraction)
                        .on_change(move |value, _, cx| {
                            let _ = change.update(cx, |player, cx| {
                                player.scrub(f64::from(value) * duration, cx)
                            });
                        })
                        .on_release(move |_, cx| {
                            let _ = release.update(cx, |player, cx| player.scrub_end(cx));
                        }),
                )
                .child(time(self.duration - self.position))
        };

        let (volume_icon, volume_text) = self.volume_icon();
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(8.0))
            .child(back)
            .child(play)
            .child(forward)
            .child(repeat);
        row = if condensed {
            row.child(div().flex_1())
        } else {
            row.child(timeline(cx))
        };
        row = row
            .child(
                icon_button("subtitles", "media-view-subtitles-symbolic", "CC", cx).on_click(
                    cx.listener(|player, _, _, cx| {
                        player.toggle_dropdown(DropdownKind::Subtitle, cx)
                    }),
                ),
            )
            .child(own("speed", "playback-speed").on_click(
                cx.listener(|player, _, _, cx| player.toggle_dropdown(DropdownKind::Speed, cx)),
            ))
            .child(
                icon_button("fullscreen", "view-fullscreen-symbolic", "⛶", cx)
                    .on_click(cx.listener(|_, _, window, _| window.toggle_fullscreen())),
            )
            .child(
                //TODO: scroll up/down on icon to change volume
                icon_button("audio", volume_icon, volume_text, cx).on_click(
                    cx.listener(|player, _, _, cx| player.toggle_dropdown(DropdownKind::Audio, cx)),
                ),
            );

        let second = condensed.then(|| div().flex().px(px(12.0)).pb(px(8.0)).child(timeline(cx)));
        div()
            .id("controls")
            .flex()
            .flex_col()
            .occlude()
            .bg(base)
            .text_color(on)
            .on_hover(cx.listener(|player, hovered, _, cx| {
                player.controls_hovered = *hovered;
                player.update_controls(*hovered, cx);
            }))
            .child(row)
            .children(second)
    }

    /// The picture, or what stands in for it, with the controls over it.
    fn stage(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let stage = div().flex_1().min_w_0().relative().flex().flex_col();
        let Some(video) = &self.video_opt else {
            return stage.child(self.empty(cx));
        };
        let has_video = video.has_video();
        let content = if has_video {
            div().size_full().bg(gpui::black()).children(
                self.picture
                    .clone()
                    .map(|picture| img(picture).size_full().object_fit(ObjectFit::Contain)),
            )
        } else {
            self.cover(cx)
        };
        let video_area = div()
            .id("video-area")
            .size_full()
            .child(content)
            .on_scroll(cx.listener(|player, event, _, cx| player.scrolled(event, cx)))
            .on_click(cx.listener(|player, event: &gpui::ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    // Undo what the first click did.
                    player.set_playing(None, cx);
                    window.toggle_fullscreen();
                } else if player.dropdown_opt.take().is_none() {
                    player.set_playing(None, cx);
                }
                cx.notify();
            }));
        let dropdown = self.dropdown_opt.map(|kind| {
            div()
                .flex()
                .justify_end()
                .px(px(8.0))
                .pb(px(8.0))
                .child(self.dropdown(kind, cx))
        });
        let overlay = div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .flex()
            .flex_col()
            .children(dropdown)
            .when(self.controls, |overlay| {
                overlay.child(self.controls(window, cx))
            });
        stage.child(video_area).child(overlay)
    }
}

impl Focusable for Player {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fullscreen = window.is_fullscreen();
        if self.mpris_state.fullscreen != fullscreen {
            self.mpris_state.fullscreen = fullscreen;
            if let Some(events) = &self.mpris_events {
                let _ = events.send(MprisEvent::State(self.mpris_state.clone()));
            }
        }
        // With a video playing, the header goes away with the controls.
        let header = (self.controls && !fullscreen).then(|| self.header(window, cx));
        let sidebar = (self.sidebar && !fullscreen).then(|| self.sidebar(cx));
        let body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .children(sidebar)
            .child(self.stage(window, cx));
        window_frame(cx)
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_mouse_move(cx.listener(|player, _, _, cx| player.update_controls(true, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|player, _, window, cx| {
                    if window.focused(cx).is_none() {
                        window.focus(&player.focus, cx);
                    }
                }),
            )
            .on_action(cx.listener(|player, _: &PlayPause, _, cx| player.set_playing(None, cx)))
            .on_action(cx.listener(|_, _: &Fullscreen, window, _| window.toggle_fullscreen()))
            .on_action(
                cx.listener(|player, _: &SeekBackward, _, cx| player.seek_relative(-10.0, cx)),
            )
            .on_action(cx.listener(|player, _: &SeekForward, _, cx| player.seek_relative(10.0, cx)))
            .on_action(cx.listener(|player, _: &NextFrame, _, cx| player.next_frame(cx)))
            .on_action(cx.listener(|player, _: &PreviousFrame, _, cx| player.previous_frame(cx)))
            .on_action(cx.listener(|player, _: &AbRepeat, _, cx| player.step_ab_repeat(cx)))
            .on_action(cx.listener(|player, _: &Dismiss, window, cx| {
                if player.menu.read(cx).is_open() {
                    player.menu.update(cx, |menu, cx| menu.close(cx));
                } else if player.dropdown_opt.take().is_none() && window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
                cx.notify();
            }))
            .on_action(
                cx.listener(|player, _: &FileOpen, window, cx| player.choose(false, window, cx)),
            )
            .on_action(cx.listener(|player, _: &FileClose, _, cx| player.close(cx)))
            .on_action(cx.listener(|player, _: &FileClearRecents, _, cx| {
                player.flags.config_state.recent_files.clear();
                player.save_config_state();
                cx.notify();
            }))
            .on_action(cx.listener(|player, action: &FileOpenRecent, window, cx| {
                if let Some(url) = player.flags.config_state.recent_files.get(action.0) {
                    player.load_url(url.clone(), window, cx);
                }
            }))
            .on_action(
                cx.listener(|player, _: &FolderOpen, window, cx| player.choose(true, window, cx)),
            )
            .on_action(cx.listener(|player, action: &FolderClose, _, cx| {
                player.close_project(action.0);
                cx.notify();
            }))
            .on_action(cx.listener(|player, action: &FolderOpenRecent, _, cx| {
                if let Some(path) = player.flags.config_state.recent_projects.get(action.0) {
                    player.open_project(path.clone());
                }
                cx.notify();
            }))
            .on_action(cx.listener(|player, _: &FolderClearRecents, _, cx| {
                player.flags.config_state.recent_projects.clear();
                player.save_config_state();
                cx.notify();
            }))
            .on_action(cx.listener(|_, _: &Quit, window, _| window.remove_window()))
            .children(header)
            .child(body)
            .children(resize_edges(window))
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let args = argparse::parse();

    if let Some(output) = args.thumbnail_opt {
        let Some(input) = args.url_opt else {
            log::error!("thumbnailer can only handle exactly one URL");
            process::exit(1);
        };

        match thumbnail::main(&input, &output, args.size_opt) {
            Ok(()) => process::exit(0),
            Err(err) => {
                log::error!("failed to thumbnail '{}': {}", input, err);
                process::exit(1);
            }
        }
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    match fork::daemon(true, true) {
        Ok(fork::Fork::Child) => (),
        Ok(fork::Fork::Parent(_child_pid)) => process::exit(0),
        Err(err) => {
            eprintln!("failed to daemonize: {:?}", err);
            process::exit(1);
        }
    }

    localize::localize();

    let config = match cosmic_config::Config::new(APP_ID, CONFIG_VERSION) {
        Ok(config_handler) => match Config::get_entry(&config_handler) {
            Ok(ok) => ok,
            Err((errs, config)) => {
                log::error!("errors loading config: {:?}", errs);
                config
            }
        },
        Err(err) => {
            log::error!("failed to create config handler: {}", err);
            Config::default()
        }
    };

    let (config_state_handler, config_state) =
        match cosmic_config::Config::new_state(APP_ID, CONFIG_VERSION) {
            Ok(config_state_handler) => {
                let config_state = ConfigState::get_entry(&config_state_handler).unwrap_or_else(
                    |(errs, config_state)| {
                        log::info!("errors loading config_state: {:?}", errs);
                        config_state
                    },
                );
                (Some(config_state_handler), config_state)
            }
            Err(err) => {
                log::error!("failed to create config_state handler: {}", err);
                (None, ConfigState::default())
            }
        };

    let flags = Flags {
        config,
        config_state_handler,
        config_state,
        url_opt: args.url_opt,
        urls: args.urls,
    };

    // For D-Bus, which the portals and MPRIS are spoken over.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();

    gpui_platform::application()
        .with_assets(Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            CosmicTheme::set_mode(flags.config.app_theme.mode(), cx);
            CosmicTheme::follow_changes(cx);
            bind_keys(cx);

            let bounds = Bounds::centered(None, size(px(1024.0), px(768.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(360.0), px(180.0))),
                window_decorations: Some(WindowDecorations::Client),
                app_id: Some(APP_ID.into()),
                titlebar: None,
                ..Default::default()
            };
            let opened = cx.open_window(options, |window, cx| {
                window.set_window_title(&fl!("xdg-name"));
                cx.new(|cx| Player::new(flags, handle, window, cx))
            });
            // Without a window there is nothing to close, so quit instead of lingering.
            cx.spawn(async move |cx| {
                if let Err(error) = opened.await {
                    log::error!("failed to open the window: {error:#}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.activate(true);
        });

    Ok(())
}
