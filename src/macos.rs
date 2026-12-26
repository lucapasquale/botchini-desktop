use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    kCGColorSpaceSRGB, CGDataProvider, CGDisplayCopyDisplayMode, CGDisplayMode, CGImage, CGPreflightScreenCaptureAccess,
    CGRequestScreenCaptureAccess, CGWindowListCopyWindowInfo, CGWindowListOption,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCScreenshotManager, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
};

use crate::audio::{AudioEncoder, SAMPLE_RATE};
use crate::frames::{Frames, Shared};
use crate::image::fit;
use crate::session::CANCELED;
use crate::video::VideoSource;
use crate::BoxErr;

const TIMEOUT: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(20);
const MIN_SIDE: f64 = 100.0;
const NORMAL_LAYER: isize = 0;
const MAX_BUFFERS: usize = 8;
const ALIGN_16: u32 = 1;
const CALL_APPS: [&str; 5] = ["com.hnc.discord", "vesktop", "legcord", "equibop", "webcord"];
pub const PERMISSION: &str = "Allow Botchini Desktop in System Settings, Privacy & Security, Screen & System Audio Recording, then reopen it";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Window,
    Screen,
}

#[derive(Clone, Debug)]
pub struct Share {
    pub kind: Kind,
    pub id: u32,
    pub name: String,
    pub app: String,
    size: (usize, usize),
}

impl Share {
    pub fn title(&self) -> String {
        self.name.clone()
    }

    pub fn app(&self) -> Option<String> {
        Some(self.app.clone()).filter(|app| !app.is_empty())
    }
}

pub struct Preview {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

struct Moved<T>(T);

unsafe impl<T> Send for Moved<T> {}

fn answer<T>(ask: impl FnOnce(mpsc::Sender<Result<Moved<T>, String>>)) -> Result<T, BoxErr> {
    let (tx, rx) = mpsc::channel();
    ask(tx);
    match rx.recv_timeout(TIMEOUT) {
        Ok(result) => Ok(result?.0),
        Err(_) => Err("macOS didn't answer".into()),
    }
}

fn reason(error: *mut NSError) -> String {
    unsafe { error.as_ref() }.map_or("unknown error".into(), |e| e.localizedDescription().to_string())
}

fn content() -> Result<Retained<SCShareableContent>, BoxErr> {
    if !CGPreflightScreenCaptureAccess() && !CGRequestScreenCaptureAccess() {
        return Err(PERMISSION.into());
    }
    answer(|tx| {
        let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
            let found = unsafe { Retained::retain(content) };
            let _ = tx.send(found.map(Moved).ok_or_else(|| reason(error)));
        });
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                true, false, &block,
            )
        };
    })
}

pub fn list() -> Result<Vec<Share>, BoxErr> {
    autoreleasepool(|_| {
        let content = content()?;
        let displays = unsafe { content.displays() };
        let mut shares: Vec<Share> = unsafe { content.windows() }
            .iter()
            .filter_map(|window| window_share(&window, &displays))
            .collect();
        shares.sort_by_key(|share| share.app.to_lowercase());
        shares.extend(displays.iter().enumerate().map(|(i, display)| {
            let id = unsafe { display.displayID() };
            let mode = CGDisplayCopyDisplayMode(id);
            let size = (CGDisplayMode::pixel_width(mode.as_deref()), CGDisplayMode::pixel_height(mode.as_deref()));
            Share { kind: Kind::Screen, id, name: format!("Screen {} ({}x{})", i + 1, size.0, size.1), app: String::new(), size }
        }));
        Ok(shares)
    })
}

fn window_share(window: &SCWindow, displays: &NSArray<SCDisplay>) -> Option<Share> {
    unsafe {
        let app = window.owningApplication()?;
        let frame = window.frame();
        let (width, height) = (frame.size.width, frame.size.height);
        let fullscreen = displays.iter().any(|display| {
            let screen = display.frame();
            screen.size.width == width && screen.size.height >= height && screen.size.height - height < MIN_SIDE
        });
        let name = window.title()?.to_string();
        let app_name = app.applicationName().to_string();
        let shareable = window.windowLayer() == NORMAL_LAYER
            && (window.isOnScreen() || fullscreen)
            && width >= MIN_SIDE
            && height >= MIN_SIDE
            && !name.trim().is_empty()
            && !app_name.trim().is_empty()
            && app.processID() != std::process::id() as i32;
        if !shareable {
            return None;
        }
        let center = (frame.origin.x + width / 2.0, frame.origin.y + height / 2.0);
        let display = displays.iter().find(|display| {
            let screen = display.frame();
            (screen.origin.x..screen.origin.x + screen.size.width).contains(&center.0)
                && (screen.origin.y..screen.origin.y + screen.size.height).contains(&center.1)
        });
        let scale = display.map_or(1.0, |display| scale(display.displayID()));
        let size = ((width * scale) as usize, (height * scale) as usize);
        Some(Share { kind: Kind::Window, id: window.windowID(), name, app: app_name, size })
    }
}

fn scale(display: u32) -> f64 {
    let mode = CGDisplayCopyDisplayMode(display);
    let (pixels, points) = (CGDisplayMode::pixel_width(mode.as_deref()), CGDisplayMode::width(mode.as_deref()));
    if points == 0 { 1.0 } else { pixels as f64 / points as f64 }
}

fn filter(
    share: &Share,
    content: &SCShareableContent,
    hidden: &[Retained<SCRunningApplication>],
) -> Result<Retained<SCContentFilter>, BoxErr> {
    unsafe {
        match share.kind {
            Kind::Window => {
                let windows = content.windows();
                let window = windows.iter().find(|w| w.windowID() == share.id).ok_or("the window is gone")?;
                Ok(SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window))
            }
            Kind::Screen => {
                let displays = content.displays();
                let display = displays.iter().find(|d| d.displayID() == share.id).ok_or("the screen is gone")?;
                Ok(SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &NSArray::from_retained_slice(hidden),
                    &NSArray::new(),
                ))
            }
        }
    }
}

fn own_app(content: &SCShareableContent) -> Vec<Retained<SCRunningApplication>> {
    let own = std::process::id() as i32;
    unsafe { content.applications() }.iter().filter(|app| unsafe { app.processID() } == own).collect()
}

fn call_apps(content: &SCShareableContent) -> Vec<Retained<SCRunningApplication>> {
    unsafe { content.applications() }.iter().filter(|app| is_call(&unsafe { app.bundleIdentifier() }.to_string())).collect()
}

fn is_call(bundle: &str) -> bool {
    let bundle = bundle.to_lowercase();
    CALL_APPS.iter().any(|app| bundle.contains(app))
}

fn picture_settings((width, height): (usize, usize)) -> Retained<SCStreamConfiguration> {
    unsafe {
        let settings = SCStreamConfiguration::new();
        settings.setWidth(width);
        settings.setHeight(height);
        settings.setPixelFormat(kCVPixelFormatType_32BGRA);
        settings.setScalesToFit(true);
        settings.setColorSpaceName(kCGColorSpaceSRGB);
        if settings.respondsToSelector(sel!(setIgnoreShadowsSingleWindow:)) {
            settings.setIgnoreShadowsSingleWindow(true);
        }
        settings
    }
}

pub fn preview(share: &Share, width: usize, height: usize) -> Option<Preview> {
    AnyClass::get(c"SCScreenshotManager")?;
    autoreleasepool(|_| {
        let content = content().ok()?;
        let filter = filter(share, &content, &own_app(&content)).ok()?;
        let settings = picture_settings(fit(share.size.0.max(1), share.size.1.max(1), width, height));
        unsafe { settings.setShowsCursor(false) };
        let image = answer(|tx| {
            let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
                let image = NonNull::new(image).map(|image| Moved(unsafe { CFRetained::retain(image) }));
                let _ = tx.send(image.ok_or_else(|| reason(error)));
            });
            unsafe {
                SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                    &filter, &settings, Some(&block),
                )
            };
        })
        .ok()?;
        let (width, height) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
        let pitch = CGImage::bytes_per_row(Some(&image));
        let data = CGDataProvider::data(CGImage::data_provider(Some(&image)).as_deref())?;
        let data = data.to_vec();
        if width == 0 || height == 0 || pitch < width * 4 || data.len() < (height - 1) * pitch + width * 4 {
            return None;
        }
        let rgba = data
            .chunks(pitch)
            .take(height)
            .flat_map(|row| row[..width * 4].chunks_exact(4).flat_map(|px| [px[2], px[1], px[0], 255]))
            .collect();
        Some(Preview { width, height, rgba })
    })
}

type OnSample = Box<dyn Fn(&CMSampleBuffer) + Send + Sync>;
type OnStop = Box<dyn Fn(String) + Send + Sync>;

struct Handlers {
    sample: OnSample,
    stopped: OnStop,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[ivars = Handlers]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn sample(&self, _stream: &SCStream, sample: &CMSampleBuffer, _kind: SCStreamOutputType) {
            (self.ivars().sample)(sample);
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            (self.ivars().stopped)(error.localizedDescription().to_string());
        }
    }
);

struct Running {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    _queue: DispatchRetained<DispatchQueue>,
}

unsafe impl Send for Running {}

impl Running {
    fn start(
        filter: &SCContentFilter,
        settings: &SCStreamConfiguration,
        kind: SCStreamOutputType,
        sample: OnSample,
        stopped: OnStop,
    ) -> Result<Self, BoxErr> {
        let output = Output::alloc().set_ivars(Handlers { sample, stopped });
        let output: Retained<Output> = unsafe { msg_send![super(output), init] };
        let queue = DispatchQueue::new("botchini-desktop.capture", None);
        let stream = unsafe {
            let delegate = ProtocolObject::from_ref(&*output);
            SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), filter, settings, Some(delegate))
        };
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*output), kind, Some(&queue))
                .map_err(|e| e.localizedDescription().to_string())?;
        }
        answer(|tx| {
            let block = RcBlock::new(move |error: *mut NSError| {
                let _ = tx.send(if error.is_null() { Ok(Moved(())) } else { Err(reason(error)) });
            });
            unsafe { stream.startCaptureWithCompletionHandler(Some(&block)) };
        })?;
        Ok(Self { stream, _output: output, _queue: queue })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = answer(|tx| {
            let block = RcBlock::new(move |_: *mut NSError| {
                let _ = tx.send(Ok(Moved(())));
            });
            unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&block)) };
        });
    }
}

struct Capture {
    _running: Running,
    done: Arc<AtomicBool>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

pub fn capture(
    share: &Share,
    limit: (usize, usize),
    fps: u32,
    cancel: &Arc<AtomicBool>,
) -> Result<Box<dyn VideoSource>, BoxErr> {
    autoreleasepool(|_| {
        let content = content()?;
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELED.into());
        }
        let filter = filter(share, &content, &own_app(&content))?;
        let settings = picture_settings(fit(share.size.0.max(1), share.size.1.max(1), limit.0, limit.1));
        unsafe {
            settings.setMinimumFrameInterval(CMTime::new(1, fps.max(1) as i32));
            settings.setQueueDepth(5);
            settings.setShowsCursor(true);
        }
        let shared = Shared::default();
        let (frames, closed) = (shared.clone(), shared.closed.clone());
        let running = Running::start(
            &filter,
            &settings,
            SCStreamOutputType::Screen,
            Box::new(move |sample| store(sample, &frames)),
            Box::new(move |e| {
                crate::log_info!("the capture stopped: {e}");
                closed.store(true, Ordering::Relaxed);
            }),
        )?;
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELED.into());
        }
        let done = Arc::new(AtomicBool::new(false));
        if share.kind == Kind::Window {
            let (id, done, closed) = (share.id, done.clone(), shared.closed.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) && window_exists(id) {
                    std::thread::sleep(CHECK_EVERY);
                }
                closed.store(true, Ordering::Relaxed);
            });
        }
        Ok(Box::new(Frames::new(shared, limit, Capture { _running: running, done })) as Box<dyn VideoSource>)
    })
}

fn window_exists(id: u32) -> bool {
    autoreleasepool(|_| {
        CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, id).is_some_and(|found| found.len() > 0)
    })
}

fn store(sample: &CMSampleBuffer, frames: &Shared) {
    let Some(buffer) = (unsafe { sample.image_buffer() }) else { return };
    unsafe {
        if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return;
        }
        let (width, height) = (CVPixelBufferGetWidth(&buffer), CVPixelBufferGetHeight(&buffer));
        let (pitch, pixels) = (CVPixelBufferGetBytesPerRow(&buffer), CVPixelBufferGetBaseAddress(&buffer));
        if !pixels.is_null() && pitch >= width * 4 {
            let pixels = std::slice::from_raw_parts(pixels.cast::<u8>(), pitch * height);
            frames.store(pixels, pitch, width, height, |_| {});
        }
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly);
    }
}

pub fn record(
    share: &Share,
    epoch: Instant,
    stop: impl Fn() -> bool,
    encoder: &mut AudioEncoder,
    started: impl FnOnce(),
) -> Result<(), BoxErr> {
    let pcm: Arc<Mutex<Vec<i16>>> = Arc::default();
    let failed: Arc<Mutex<Option<String>>> = Arc::default();
    let mut started = Some(started);
    let mut left_out: Vec<i32> = vec![];
    let mut running: Option<Running> = None;
    let mut next_check = Instant::now();

    while !stop() {
        if Instant::now() >= next_check {
            next_check = Instant::now() + CHECK_EVERY;
            if running.is_none() || share.kind == Kind::Screen {
                autoreleasepool(|_| {
                    let content = content()?;
                    let calls = call_apps(&content);
                    let pids: Vec<i32> = calls.iter().map(|app| unsafe { app.processID() }).collect();
                    if running.is_none() || pids != left_out {
                        running = None;
                        running = Some(listen(&*filter(share, &content, &calls)?, &pcm, &failed)?);
                        left_out = pids;
                    }
                    Ok::<_, BoxErr>(())
                })?;
                if let Some(started) = started.take() {
                    started();
                }
            }
        }
        if let Some(e) = failed.lock().unwrap().take() {
            return Err(e.into());
        }
        let samples = std::mem::take(&mut *pcm.lock().unwrap());
        if !encoder.push(&samples, epoch.elapsed())? {
            break;
        }
        std::thread::sleep(TICK);
    }
    Ok(())
}

fn listen(
    filter: &SCContentFilter,
    pcm: &Arc<Mutex<Vec<i16>>>,
    failed: &Arc<Mutex<Option<String>>>,
) -> Result<Running, BoxErr> {
    let settings = picture_settings((2, 2));
    unsafe {
        settings.setMinimumFrameInterval(CMTime::new(1, 1));
        settings.setCapturesAudio(true);
        settings.setExcludesCurrentProcessAudio(true);
        settings.setSampleRate(SAMPLE_RATE as isize);
        settings.setChannelCount(2);
    }
    let (pcm, failed, unread) = (pcm.clone(), failed.clone(), failed.clone());
    Running::start(
        filter,
        &settings,
        SCStreamOutputType::Audio,
        Box::new(move |sample| {
            if let Err(e) = append(sample, &mut pcm.lock().unwrap()) {
                *unread.lock().unwrap() = Some(e.to_string());
            }
        }),
        Box::new(move |e| *failed.lock().unwrap() = Some(e)),
    )
}

#[repr(C)]
struct Buffers {
    count: u32,
    buffers: [AudioBuffer; MAX_BUFFERS],
}

fn append(sample: &CMSampleBuffer, pcm: &mut Vec<i16>) -> Result<(), BoxErr> {
    let empty = AudioBuffer { mNumberChannels: 0, mDataByteSize: 0, mData: std::ptr::null_mut() };
    let mut list = Buffers { count: 0, buffers: [empty; MAX_BUFFERS] };
    let mut block = std::ptr::null_mut();
    let mut size = 0;
    unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            &mut size,
            std::ptr::null_mut(),
            0,
            None,
            None,
            ALIGN_16,
            std::ptr::null_mut(),
        );
    }
    if size > size_of::<Buffers>() {
        return Err(format!("could not read the sound: {size} bytes of buffers").into());
    }
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            std::ptr::null_mut(),
            (&raw mut list).cast::<AudioBufferList>(),
            size,
            None,
            None,
            ALIGN_16,
            &mut block,
        )
    };
    let block = NonNull::new(block).map(|block| unsafe { CFRetained::from_raw(block) });
    if status != 0 || block.is_none() {
        return Err(format!("could not read the sound: {status}").into());
    }
    let samples: Vec<&[f32]> = list.buffers[..(list.count as usize).min(MAX_BUFFERS)]
        .iter()
        .filter(|buffer| !buffer.mData.is_null())
        .map(|buffer| unsafe {
            std::slice::from_raw_parts(buffer.mData.cast::<f32>(), buffer.mDataByteSize as usize / 4)
        })
        .collect();
    let to_i16 = |sample: f32| (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
    match samples[..] {
        [both] if list.buffers[0].mNumberChannels == 2 => pcm.extend(both.iter().map(|&s| to_i16(s))),
        [one] => pcm.extend(one.iter().flat_map(|&s| [to_i16(s); 2])),
        [left, right, ..] => pcm.extend(left.iter().zip(right).flat_map(|(&l, &r)| [to_i16(l), to_i16(r)])),
        [] => {}
    }
    Ok(())
}
