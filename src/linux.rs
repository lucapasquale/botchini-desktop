use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, ResponseError};
use futures_lite::{future, StreamExt};
use pipewire as pw;
use pw::keys;
use pw::properties::properties;
use pw::registry::GlobalObject;
use pw::spa;
use pw::stream::{StreamBox, StreamFlags, StreamState};
use pw::types::ObjectType;
use spa::buffer::meta::MetaVideoCrop;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::param::ParamType;
use spa::pod::{object, property, Object, Pod, Property, Value};
use spa::utils::dict::DictRef;
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes};

use crate::audio::{AudioEncoder, CHANNELS, SAMPLE_RATE};
use crate::frames::{Frames, Shared};
use crate::session::CANCELED;
use crate::video::VideoSource;
use crate::BoxErr;

const TICK: Duration = Duration::from_millis(20);
const STILL_SCREEN: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LIST_TIMEOUT: Duration = Duration::from_secs(2);
const CALL_APPS: [&str; 6] = ["discord", "vesktop", "legcord", "equibop", "webcord", "webrtc voiceengine"];

#[derive(Clone, Debug, PartialEq)]
pub enum Sound {
    AllButDiscord,
    App(String),
    Off,
}

#[derive(Clone, Debug)]
pub struct Share {
    pub sound: Sound,
}

impl Share {
    pub fn title(&self) -> String {
        "your screen".into()
    }

    pub fn app(&self) -> Option<String> {
        None
    }
}

struct Portal {
    node: u32,
    remote: OwnedFd,
}

struct Capture {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

pub fn capture(
    _share: &Share,
    limit: (usize, usize),
    fps: u32,
    cancel: &Arc<AtomicBool>,
) -> Result<Box<dyn VideoSource>, BoxErr> {
    let shared = Shared::default();
    let mut capture = Capture { stop: Arc::default(), threads: vec![] };

    let (tx, opened) = mpsc::channel();
    let (closed, stop, canceled) = (shared.closed.clone(), capture.stop.clone(), cancel.clone());
    capture.threads.push(std::thread::spawn(move || {
        let stopped = || stop.load(Ordering::Relaxed) || canceled.load(Ordering::Relaxed);
        if let Err(e) = future::block_on(future::or(hold_portal(&tx), wait_for(stopped))) {
            let _ = tx.send(Err(e));
        }
        closed.store(true, Ordering::Relaxed);
    }));
    let portal = opened.recv().map_err(|_| "the screen picker crashed")??;

    let (tx, started) = mpsc::channel();
    let (frames, stop) = (shared.clone(), capture.stop.clone());
    capture.threads.push(std::thread::spawn(move || {
        if let Err(e) = receive(portal, fps, &frames, &stop, &tx) {
            crate::log_warn!("screen capture: {e}");
            let _ = tx.send(Err(e));
        }
        frames.closed.store(true, Ordering::Relaxed);
    }));
    match started.recv_timeout(CONNECT_TIMEOUT) {
        Ok(result) => result?,
        Err(_) => return Err("the screen capture didn't start".into()),
    }
    Ok(Box::new(Frames::new(shared, limit, capture)))
}

async fn wait_for(done: impl Fn() -> bool) -> Result<(), BoxErr> {
    while !done() {
        async_io::Timer::after(Duration::from_millis(100)).await;
    }
    Err(CANCELED.into())
}

async fn hold_portal(opened: &mpsc::Sender<Result<Portal, BoxErr>>) -> Result<(), BoxErr> {
    let missing = |e: ashpd::Error| -> BoxErr {
        match e {
            ashpd::Error::Response(ResponseError::Cancelled) => "nothing was picked".into(),
            e => format!("this desktop can't share its screen (no ScreenCast portal): {e}").into(),
        }
    };
    let proxy = Screencast::new().await.map_err(missing)?;
    let sources = proxy.available_source_types().await.map_err(missing)?;
    let cursors = proxy.available_cursor_modes().await.unwrap_or(CursorMode::HIDDEN);
    let cursor = if cursors.contains(CursorMode::EMBEDDED) { CursorMode::EMBEDDED } else { CursorMode::HIDDEN };
    let session = proxy.create_session(Default::default()).await.map_err(missing)?;
    let options = SelectSourcesOptions::default()
        .set_cursor_mode(cursor)
        .set_sources(sources & (SourceType::MONITOR | SourceType::WINDOW))
        .set_multiple(false)
        .set_persist_mode(PersistMode::DoNot);
    proxy.select_sources(&session, options).await.map_err(missing)?;
    let mut closed = session.receive_closed().await?;
    let reply = proxy.start(&session, None, Default::default()).await.map_err(missing)?.response().map_err(missing)?;
    let node = reply.streams().first().ok_or("nothing was picked")?.pipe_wire_node_id();
    let remote = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
    opened.send(Ok(Portal { node, remote }))?;
    closed.next().await;
    Ok(())
}

#[derive(Default)]
struct Video {
    format: VideoInfoRaw,
    size: (usize, usize),
    shown: bool,
    waiting: Rc<Cell<Option<(Instant, (usize, usize))>>>,
}

fn receive(
    portal: Portal,
    fps: u32,
    shared: &Shared,
    stop: &AtomicBool,
    started: &mpsc::Sender<Result<(), BoxErr>>,
) -> Result<(), BoxErr> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_fd_rc(portal.remote, None)?;
    let stream = StreamBox::new(
        &core,
        "botchini-desktop",
        properties! {
            *keys::MEDIA_TYPE => "Video",
            *keys::MEDIA_CATEGORY => "Capture",
            *keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let ended: Rc<RefCell<Option<Result<(), String>>>> = Rc::default();
    let state = ended.clone();
    let waiting: Rc<Cell<Option<(Instant, (usize, usize))>>> = Rc::default();
    let (frames, shown) = (shared.clone(), started.clone());
    let _listener = stream
        .add_local_listener_with_user_data(Video { waiting: waiting.clone(), ..Video::default() })
        .state_changed(move |_, _, old, new| match new {
            StreamState::Error(e) => *state.borrow_mut() = Some(Err(e)),
            StreamState::Unconnected if old != StreamState::Unconnected => *state.borrow_mut() = Some(Ok(())),
            _ => {}
        })
        .param_changed(|stream, video, id, param| {
            let Some(param) = param.filter(|_| id == ParamType::Format.as_raw()) else { return };
            if video.format.parse(param).is_err() {
                return;
            }
            let size = video.format.size();
            video.size = (size.width as usize, size.height as usize);
            if !video.shown {
                video.waiting.set(Some((Instant::now(), video.size)));
            }
            let (buffers, crop) = (bytes(readable_buffers()), bytes(video_crop()));
            let mut params = [&buffers, &crop].map(|param| Pod::from_bytes(param).unwrap());
            if let Err(e) = stream.update_params(&mut params) {
                crate::log_warn!("screen capture buffers: {e}");
            }
        })
        .process(move |stream, video| {
            let mut newest = None;
            while let Some(buffer) = stream.dequeue_buffer() {
                newest = Some(buffer);
            }
            let Some(mut buffer) = newest else { return };
            let crop = buffer
                .find_meta::<MetaVideoCrop>()
                .map(|crop| crop.meta_region())
                .filter(|crop| crop.is_valid())
                .map(|crop| (crop.position(), crop.size()));
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let (offset, size, stride) = (data.chunk().offset(), data.chunk().size(), data.chunk().stride());
            let (width, height) = video.size;
            let Some(pixels) = data.data().and_then(|pixels| pixels.get(offset as usize..)) else { return };
            let (x, y, w, h) = match crop {
                Some((at, size)) if at.x >= 0 && at.y >= 0 => {
                    let (x, y) = ((at.x as usize).min(width), (at.y as usize).min(height));
                    (x, y, (size.width as usize).min(width - x), (size.height as usize).min(height - y))
                }
                _ => (0, 0, width, height),
            };
            let pitch = if stride > 0 { stride as usize } else { width * 4 };
            if size == 0 || w == 0 || h == 0 || pitch < width * 4 || pixels.len() < (y + h - 1) * pitch + (x + w) * 4 {
                return;
            }
            let swap = matches!(video.format.format(), VideoFormat::RGBx | VideoFormat::RGBA);
            frames.store(&pixels[y * pitch + x * 4..], pitch, w, h, |bgra| {
                if swap {
                    bgra.chunks_exact_mut(4).for_each(|px| px.swap(0, 2));
                }
            });
            video.shown = true;
            video.waiting.set(None);
            let _ = shown.send(Ok(()));
        })
        .register()?;

    let format = bytes(video_format(fps));
    let mut params = [Pod::from_bytes(&format).ok_or("bad video format")?];
    let flags = StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS;
    stream.connect(Direction::Input, Some(portal.node), flags, &mut params)?;

    while !stop.load(Ordering::Relaxed) {
        main_loop.loop_().iterate(pw::loop_::Timeout::Finite(TICK));
        if let Some(result) = ended.borrow_mut().take() {
            return result.map_err(Into::into);
        }
        if let Some((_, (width, height))) = waiting.get().filter(|(since, _)| since.elapsed() > STILL_SCREEN) {
            waiting.set(None);
            shared.store(&vec![0; width * height * 4], width * 4, width, height, |_| {});
            let _ = started.send(Ok(()));
        }
    }
    Ok(())
}

fn bytes(object: Object) -> Vec<u8> {
    let out = std::io::Cursor::new(Vec::new());
    let (out, _) = spa::pod::serialize::PodSerializer::serialize(out, &Value::Object(object)).expect("a valid object");
    out.into_inner()
}

fn video_format(fps: u32) -> Object {
    object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat, Choice, Enum, Id,
            VideoFormat::BGRx, VideoFormat::BGRx, VideoFormat::BGRA, VideoFormat::RGBx, VideoFormat::RGBA
        ),
        property!(
            FormatProperties::VideoSize, Choice, Range, Rectangle,
            Rectangle { width: 1920, height: 1080 },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 16384, height: 16384 }
        ),
        property!(
            FormatProperties::VideoFramerate, Choice, Range, Fraction,
            Fraction { num: fps, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: fps, denom: 1 }
        ),
        property!(
            FormatProperties::VideoMaxFramerate, Choice, Range, Fraction,
            Fraction { num: fps, denom: 1 },
            Fraction { num: 1, denom: 1 },
            Fraction { num: fps, denom: 1 }
        ),
    )
}

fn readable_buffers() -> Object {
    let kinds = 1 << spa::sys::SPA_DATA_MemPtr | 1 << spa::sys::SPA_DATA_MemFd;
    Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property::new(
            spa::sys::SPA_PARAM_BUFFERS_dataType,
            Value::Choice(spa::pod::ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags { default: kinds, flags: vec![kinds] },
            ))),
        )],
    }
}

fn video_crop() -> Object {
    Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(spa::sys::SPA_META_VideoCrop))),
            Property::new(
                spa::sys::SPA_PARAM_META_size,
                Value::Int(size_of::<spa::sys::spa_meta_region>() as i32),
            ),
        ],
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Player {
    name: String,
    process: String,
}

impl Player {
    fn of(props: &DictRef) -> Option<Self> {
        let name = [*keys::APP_NAME, *keys::NODE_DESCRIPTION, *keys::NODE_NAME]
            .into_iter()
            .filter_map(|key| props.get(key))
            .find(|name| !name.trim().is_empty())?;
        let process = props.get(*keys::APP_PROCESS_BINARY).unwrap_or_default();
        Some(Self { name: name.trim().to_owned(), process: process.to_owned() })
    }

    fn is_call(&self) -> bool {
        let names = [&self.name, &self.process].map(|name| name.to_lowercase());
        CALL_APPS.iter().any(|app| names.iter().any(|name| name.contains(app)))
    }

    fn is_wanted(&self, sound: &Sound) -> bool {
        match sound {
            Sound::AllButDiscord => !self.is_call(),
            Sound::App(name) => *name == self.name,
            Sound::Off => false,
        }
    }
}

struct Port {
    node: u32,
    input: bool,
    channel: String,
}

struct Node {
    player: Rc<RefCell<Option<Player>>>,
    _listener: pw::node::NodeListener,
    _proxy: pw::node::Node,
}

#[derive(Default)]
struct Graph {
    nodes: HashMap<u32, Node>,
    ports: HashMap<u32, Port>,
}

impl Graph {
    fn add(&mut self, registry: &pw::registry::Registry, global: &GlobalObject<&DictRef>) {
        let Some(props) = global.props else { return };
        match global.type_ {
            ObjectType::Node if props.get(*keys::MEDIA_CLASS) == Some("Stream/Output/Audio") => {
                let Ok(proxy) = registry.bind::<pw::node::Node, _>(global) else { return };
                let player: Rc<RefCell<Option<Player>>> = Rc::default();
                let found = player.clone();
                let listener = proxy
                    .add_listener_local()
                    .info(move |info| {
                        if let Some(player) = info.props().and_then(Player::of) {
                            *found.borrow_mut() = Some(player);
                        }
                    })
                    .register();
                self.nodes.insert(global.id, Node { player, _listener: listener, _proxy: proxy });
            }
            ObjectType::Port => {
                let Some(node) = props.get(*keys::NODE_ID).and_then(|id| id.parse().ok()) else { return };
                let input = props.get(*keys::PORT_DIRECTION) == Some("in");
                let channel = props.get(*keys::AUDIO_CHANNEL).unwrap_or("MONO").to_owned();
                self.ports.insert(global.id, Port { node, input, channel });
            }
            _ => {}
        }
    }

    fn remove(&mut self, id: u32) {
        self.nodes.remove(&id);
        self.ports.remove(&id);
    }

    fn wanted_links(&self, own: u32, sound: &Sound) -> Vec<(u32, u32)> {
        let plays = |node: u32| {
            let player = self.nodes.get(&node).and_then(|node| node.player.borrow().clone());
            player.is_some_and(|player| player.is_wanted(sound))
        };
        let inputs: Vec<_> = self.ports.iter().filter(|(_, port)| port.node == own && port.input).collect();
        self.ports
            .iter()
            .filter(|(_, port)| !port.input && plays(port.node))
            .flat_map(|(&from, port)| {
                let to = move |(id, input): &&(&u32, &Port)| {
                    let _ = id;
                    sides(&port.channel).contains(&input.channel.as_str())
                };
                inputs.iter().filter(to).map(move |(to, _)| (from, **to))
            })
            .collect()
    }
}

fn sides(channel: &str) -> &'static [&'static str] {
    match channel {
        "FL" | "RL" | "SL" | "AUX0" => &["FL"],
        "FR" | "RR" | "SR" | "AUX1" => &["FR"],
        "MONO" | "FC" => &["FL", "FR"],
        _ => &[],
    }
}

fn watch(registry: &pw::registry::RegistryRc) -> (Rc<RefCell<Graph>>, pw::registry::Listener) {
    let graph: Rc<RefCell<Graph>> = Rc::default();
    let (added, removed, weak) = (graph.clone(), graph.clone(), registry.downgrade());
    let listener = registry
        .add_listener_local()
        .global(move |global| {
            if let Some(registry) = weak.upgrade() {
                added.borrow_mut().add(&registry, global);
            }
        })
        .global_remove(move |id| removed.borrow_mut().remove(id))
        .register();
    (graph, listener)
}

pub fn players() -> Result<Vec<String>, BoxErr> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let (graph, _listener) = watch(&registry);
    for _ in 0..2 {
        let done = Rc::new(Cell::new(false));
        let (pending, answered) = (core.sync(0)?, done.clone());
        let _core = core
            .add_listener_local()
            .done(move |id, seq| answered.set(answered.get() || (id == pw::core::PW_ID_CORE && seq == pending)))
            .register();
        let deadline = Instant::now() + LIST_TIMEOUT;
        while !done.get() && Instant::now() < deadline {
            main_loop.loop_().iterate(pw::loop_::Timeout::Finite(TICK));
        }
    }
    let graph = graph.borrow();
    let names: BTreeSet<_> =
        graph.nodes.values().filter_map(|node| Some(node.player.borrow().as_ref()?.name.clone())).collect();
    Ok(names.into_iter().collect())
}

pub fn record(
    share: &Share,
    epoch: Instant,
    stop: impl Fn() -> bool,
    encoder: &mut AudioEncoder,
    started: impl FnOnce(),
) -> Result<(), BoxErr> {
    if share.sound == Sound::Off {
        return Err("sound is off".into());
    }
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None).map_err(|e| format!("could not reach PipeWire: {e}"))?;
    let registry = core.get_registry_rc()?;
    let (graph, _registry_listener) = watch(&registry);

    let failed: Rc<RefCell<Option<String>>> = Rc::default();
    let lost = failed.clone();
    let _core = core
        .add_listener_local()
        .error(move |id, _, _, message| {
            if id == pw::core::PW_ID_CORE {
                *lost.borrow_mut() = Some(message.to_owned());
            }
        })
        .register();

    let stream = StreamBox::new(
        &core,
        "botchini-desktop",
        properties! {
            *keys::MEDIA_TYPE => "Audio",
            *keys::MEDIA_CATEGORY => "Capture",
            *keys::MEDIA_ROLE => "Production",
            *keys::NODE_NAME => "botchini-desktop",
            *keys::NODE_AUTOCONNECT => "false",
            *keys::NODE_ALWAYS_PROCESS => "true",
        },
    )?;
    let pcm: Rc<RefCell<Vec<i16>>> = Rc::default();
    let captured = pcm.clone();
    let _listener = stream
        .add_local_listener::<()>()
        .process(move |stream, _| {
            while let Some(mut buffer) = stream.dequeue_buffer() {
                let Some(data) = buffer.datas_mut().first_mut() else { continue };
                let (from, len) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(samples) = data.data().and_then(|data| data.get(from..from + len)) else { continue };
                captured.borrow_mut().extend(samples.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])));
            }
        })
        .register()?;

    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(SAMPLE_RATE as u32);
    info.set_channels(CHANNELS as u32);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[..2].copy_from_slice(&[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]);
    info.set_position(position);
    let format = bytes(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    let mut params = [Pod::from_bytes(&format).ok_or("bad audio format")?];
    stream.connect(Direction::Input, None, StreamFlags::MAP_BUFFERS, &mut params)?;

    let mut started = Some(started);
    let mut links: HashMap<(u32, u32), pw::link::Link> = HashMap::new();
    while !stop() {
        main_loop.loop_().iterate(pw::loop_::Timeout::Finite(TICK));
        if let Some(e) = failed.borrow_mut().take() {
            return Err(format!("PipeWire: {e}").into());
        }
        let wanted = graph.borrow().wanted_links(stream.node_id(), &share.sound);
        links.retain(|link, _| wanted.contains(link));
        for link in wanted {
            if !links.contains_key(&link) {
                let props = properties! {
                    *keys::LINK_OUTPUT_PORT => link.0.to_string(),
                    *keys::LINK_INPUT_PORT => link.1.to_string(),
                };
                links.insert(link, core.create_object("link-factory", &props)?);
            }
        }
        match stream.state() {
            StreamState::Error(e) => return Err(format!("PipeWire: {e}").into()),
            StreamState::Paused | StreamState::Streaming => {
                if let Some(started) = started.take() {
                    started();
                }
            }
            _ => {}
        }
        if !encoder.push(&std::mem::take(&mut *pcm.borrow_mut()), epoch.elapsed())? {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(name: &str, process: &str) -> Player {
        Player { name: name.into(), process: process.into() }
    }

    #[test]
    fn leaves_calls_out_of_the_sound() {
        for call in [player("WEBRTC VoiceEngine", "electron"), player("Chromium", "DiscordCanary"), player("vesktop", "")] {
            assert!(!call.is_wanted(&Sound::AllButDiscord), "{call:?}");
        }
        let game = player("Hades", "wine64-preloader");
        assert!(game.is_wanted(&Sound::AllButDiscord));
        assert!(game.is_wanted(&Sound::App("Hades".into())));
        assert!(!game.is_wanted(&Sound::App("Firefox".into())));
        assert!(!game.is_wanted(&Sound::Off));
    }
}
