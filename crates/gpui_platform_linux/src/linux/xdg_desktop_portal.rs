//! Provides a [calloop] event source from [XDG Desktop Portal] events
//!
//! This module uses the [ashpd] crate

use ashpd::desktop::settings::{ColorScheme, Settings};
use calloop::channel::{Channel, Sender};
use calloop::{EventSource, Poll, PostAction, Readiness, Token, TokenFactory};
use futures::future::{BoxFuture, ready};
use futures::{Stream, StreamExt};

use gpui::{BackgroundExecutor, Task, WindowAppearance};

use crate::linux::SystemTextRenderingMode;

pub(super) enum Event {
    WindowAppearance(WindowAppearance),
    #[cfg_attr(feature = "x11", allow(dead_code))]
    CursorTheme(String),
    #[cfg_attr(feature = "x11", allow(dead_code))]
    CursorSize(u32),
    ButtonLayout(String),
    #[cfg_attr(feature = "x11", allow(dead_code))]
    TextScaleFactor(f32),
    TextRenderingMode(SystemTextRenderingMode),
}

const GNOME_INTERFACE: &str = "org.gnome.desktop.interface";
const FONT_ANTIALIASING: &str = "font-antialiasing";
const FONT_RGBA_ORDER: &str = "font-rgba-order";

/// Forwards desktop settings from the portal to the event loop.
///
/// Owns the task that listens to the portal, so removing the source from the loop cancels it and
/// releases its D-Bus subscriptions.
pub(super) struct XDPEventSource {
    channel: Channel<Event>,
    _listener: Task<()>,
}

impl XDPEventSource {
    pub(super) fn new(executor: &BackgroundExecutor) -> Self {
        let (sender, channel) = calloop::channel::channel();
        let listener = executor.spawn(async move {
            if let Err(error) = listen(sender).await {
                log::debug!("stopped listening to desktop portal settings: {error:#}");
            }
        });
        Self {
            channel,
            _listener: listener,
        }
    }
}

fn valid_setting_changes<T>(
    changes: impl Stream<Item = ashpd::Result<T>> + Unpin,
    key: &'static str,
) -> impl Stream<Item = ashpd::Result<T>> + Unpin {
    changes.filter(move |change| {
        if let Err(error) = change {
            log::debug!("пропускаю обновление настройки портала {key}: {error:#}");
        }
        ready(change.is_ok())
    })
}

async fn listen(sender: Sender<Event>) -> anyhow::Result<()> {
    let settings = Settings::new().await?;

    // Each listener runs until its stream or the channel closes. They're joined rather than
    // spawned, so that cancelling this future cancels them all.
    let mut listeners: Vec<BoxFuture<'_, anyhow::Result<()>>> = Vec::new();

    // Subscribe before the first read so that no change is missed in between. Read the rendering
    // mode before the other settings, because windows paint text in the default mode until then.
    for key in [FONT_ANTIALIASING, FONT_RGBA_ORDER] {
        let Ok(mut changes) = settings
            .receive_setting_changed_with_args::<String>(GNOME_INTERFACE, key)
            .await
            .map(|changes| valid_setting_changes(changes, key))
        else {
            continue;
        };
        let sender = sender.clone();
        let settings = &settings;
        listeners.push(Box::pin(async move {
            while let Some(change) = changes.next().await {
                change?;
                if let Some(mode) = read_text_rendering_mode(settings).await {
                    sender.send(Event::TextRenderingMode(mode))?;
                }
            }
            anyhow::Ok(())
        }));
    }
    if let Some(mode) = read_text_rendering_mode(&settings).await {
        sender.send(Event::TextRenderingMode(mode))?;
    }

    if let Ok(mut cursor_theme_changed) = settings
        .receive_setting_changed_with_args("org.gnome.desktop.interface", "cursor-theme")
        .await
        .map(|changes| valid_setting_changes(changes, "cursor-theme"))
    {
        let sender = sender.clone();
        listeners.push(Box::pin(async move {
            while let Some(theme) = cursor_theme_changed.next().await {
                sender.send(Event::CursorTheme(theme?))?;
            }
            anyhow::Ok(())
        }));
    }

    if let Ok(mut cursor_size_changed) = settings
        .receive_setting_changed_with_args::<i32>("org.gnome.desktop.interface", "cursor-size")
        .await
        .map(|changes| valid_setting_changes(changes, "cursor-size"))
    {
        let sender = sender.clone();
        listeners.push(Box::pin(async move {
            while let Some(size) = cursor_size_changed.next().await {
                if let Some(size) = cursor_size(size?) {
                    sender.send(Event::CursorSize(size))?;
                }
            }
            anyhow::Ok(())
        }));
    }

    if let Ok(mut button_layout_changed) = settings
        .receive_setting_changed_with_args("org.gnome.desktop.wm.preferences", "button-layout")
        .await
        .map(|changes| valid_setting_changes(changes, "button-layout"))
    {
        let sender = sender.clone();
        listeners.push(Box::pin(async move {
            while let Some(layout) = button_layout_changed.next().await {
                sender.send(Event::ButtonLayout(layout?))?;
            }
            anyhow::Ok(())
        }));
    }

    if let Ok(mut text_scale_changed) = settings
        .receive_setting_changed_with_args::<f64>(
            "org.gnome.desktop.interface",
            "text-scaling-factor",
        )
        .await
        .map(|changes| valid_setting_changes(changes, "text-scaling-factor"))
    {
        let sender = sender.clone();
        listeners.push(Box::pin(async move {
            while let Some(scale) = text_scale_changed.next().await {
                if let Some(scale) = text_scale_factor(scale?) {
                    sender.send(Event::TextScaleFactor(scale))?;
                }
            }
            anyhow::Ok(())
        }));
    }

    if let Ok(mut appearance_changed) = settings.receive_color_scheme_changed().await {
        let sender = sender.clone();
        listeners.push(Box::pin(async move {
            while let Some(scheme) = appearance_changed.next().await {
                sender.send(Event::WindowAppearance(
                    window_appearance_from_color_scheme(scheme),
                ))?;
            }
            anyhow::Ok(())
        }));
    }

    if let Ok(initial_appearance) = settings.color_scheme().await {
        sender.send(Event::WindowAppearance(
            window_appearance_from_color_scheme(initial_appearance),
        ))?;
    }
    if let Ok(initial_theme) = settings
        .read::<String>("org.gnome.desktop.interface", "cursor-theme")
        .await
    {
        sender.send(Event::CursorTheme(initial_theme))?;
    }

    // If u32 is used here, it throws invalid type error
    if let Ok(initial_size) = settings
        .read::<i32>("org.gnome.desktop.interface", "cursor-size")
        .await
    {
        if let Some(size) = cursor_size(initial_size) {
            sender.send(Event::CursorSize(size))?;
        }
    }

    if let Ok(initial_layout) = settings
        .read::<String>("org.gnome.desktop.wm.preferences", "button-layout")
        .await
    {
        sender.send(Event::ButtonLayout(initial_layout))?;
    }

    if let Ok(initial_scale) = settings
        .read::<f64>("org.gnome.desktop.interface", "text-scaling-factor")
        .await
    {
        if let Some(scale) = text_scale_factor(initial_scale) {
            sender.send(Event::TextScaleFactor(scale))?;
        }
    }

    for result in futures::future::join_all(listeners).await {
        result?;
    }
    Ok(())
}

impl EventSource for XDPEventSource {
    type Event = Event;
    type Metadata = ();
    type Ret = ();
    type Error = anyhow::Error;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        let action = self.channel.process_events(readiness, token, |evt, _| {
            if let calloop::channel::Event::Msg(msg) = evt {
                (callback)(msg, &mut ())
            }
        })?;

        Ok(action)
    }

    fn register(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.channel.register(poll, token_factory)?;

        Ok(())
    }

    fn reregister(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.channel.reregister(poll, token_factory)?;

        Ok(())
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.channel.unregister(poll)?;

        Ok(())
    }
}

fn cursor_size(value: i32) -> Option<u32> {
    u32::try_from(value).ok().filter(|&size| size > 0)
}

const MIN_TEXT_SCALE_FACTOR: f32 = 0.5;
const MAX_TEXT_SCALE_FACTOR: f32 = 3.;

fn text_scale_factor(value: f64) -> Option<f32> {
    if !value.is_finite() || value <= 0. {
        return None;
    }
    Some((value as f32).clamp(MIN_TEXT_SCALE_FACTOR, MAX_TEXT_SCALE_FACTOR))
}

/// GNOME's `font-antialiasing` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontAntialiasing {
    None,
    Grayscale,
    Rgba,
}

impl FontAntialiasing {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "grayscale" => Some(Self::Grayscale),
            "rgba" => Some(Self::Rgba),
            _ => None,
        }
    }
}

/// GNOME's `font-rgba-order` setting: the order of a panel's subpixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubpixelOrder {
    Rgb,
    Bgr,
    Vrgb,
    Vbgr,
}

impl SubpixelOrder {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "rgb" => Some(Self::Rgb),
            "bgr" => Some(Self::Bgr),
            "vrgb" => Some(Self::Vrgb),
            "vbgr" => Some(Self::Vbgr),
            _ => None,
        }
    }
}

/// Reads the desktop's rendering mode, or `None` if it doesn't report a known antialiasing mode.
async fn read_text_rendering_mode(settings: &Settings) -> Option<SystemTextRenderingMode> {
    let (antialiasing, order) = futures::join!(
        settings.read::<String>(GNOME_INTERFACE, FONT_ANTIALIASING),
        settings.read::<String>(GNOME_INTERFACE, FONT_RGBA_ORDER),
    );
    let antialiasing = FontAntialiasing::parse(&antialiasing.ok()?)?;
    // A desktop without `font-rgba-order` gets its default.
    let order = order
        .ok()
        .and_then(|order| SubpixelOrder::parse(&order))
        .unwrap_or(SubpixelOrder::Rgb);
    Some(text_rendering_mode(antialiasing, order))
}

fn text_rendering_mode(
    antialiasing: FontAntialiasing,
    order: SubpixelOrder,
) -> SystemTextRenderingMode {
    match antialiasing {
        // GPUI has no unantialiased mode, and grayscale is closest.
        FontAntialiasing::None | FontAntialiasing::Grayscale => SystemTextRenderingMode::Grayscale,
        FontAntialiasing::Rgba => match order {
            SubpixelOrder::Rgb => SystemTextRenderingMode::Subpixel,
            // The rasterizer only produces horizontal RGB subpixel masks, which would fringe on
            // other panels.
            SubpixelOrder::Bgr | SubpixelOrder::Vrgb | SubpixelOrder::Vbgr => {
                SystemTextRenderingMode::Grayscale
            }
        },
    }
}

fn window_appearance_from_color_scheme(cs: ColorScheme) -> WindowAppearance {
    match cs {
        ColorScheme::PreferDark => WindowAppearance::Dark,
        ColorScheme::PreferLight => WindowAppearance::Light,
        ColorScheme::NoPreference => WindowAppearance::Light,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Event, FontAntialiasing, SubpixelOrder, SystemTextRenderingMode, XDPEventSource,
        cursor_size, text_rendering_mode, text_scale_factor,
    };
    use ashpd::zbus::{Connection, OwnedVariant, Variant, fdo};
    use std::{collections::BTreeMap, time::Duration};

    #[test]
    fn removes_source_when_portal_listener_stops() {
        let mut event_loop = calloop::EventLoop::<Vec<Event>>::try_new().unwrap();
        let handle = event_loop.handle();
        let (sender, channel) = calloop::channel::channel();
        let source = XDPEventSource {
            channel,
            _listener: gpui::Task::ready(()),
        };
        let token = handle
            .insert_source(source, |event, _, events| events.push(event))
            .unwrap();

        let mut events = Vec::new();
        sender.send(Event::CursorSize(24)).unwrap();
        event_loop.dispatch(Duration::ZERO, &mut events).unwrap();
        assert!(matches!(events.as_slice(), [Event::CursorSize(24)]));
        handle.update(&token).unwrap();

        drop(sender);
        event_loop.dispatch(Duration::ZERO, &mut events).unwrap();
        assert!(matches!(
            handle.update(&token),
            Err(calloop::Error::InvalidToken)
        ));
    }

    #[test]
    fn cursor_size_ignores_non_positive_updates() {
        let sizes: Vec<_> = [1, 24, -1, 0].into_iter().filter_map(cursor_size).collect();
        assert_eq!(sizes, [1, 24]);
    }

    #[test]
    fn text_scale_factor_is_clamped_to_a_usable_range() {
        assert_eq!(text_scale_factor(1.0), Some(1.0));
        assert_eq!(text_scale_factor(1.25), Some(1.25));
        assert_eq!(text_scale_factor(2.0), Some(2.0));
        assert_eq!(text_scale_factor(0.1), Some(0.5), "clamped up");
        assert_eq!(text_scale_factor(10.0), Some(3.0), "clamped down");
        assert_eq!(text_scale_factor(0.0), None, "not a factor");
        assert_eq!(text_scale_factor(-1.0), None);
        assert_eq!(text_scale_factor(f64::NAN), None);
        assert_eq!(text_scale_factor(f64::INFINITY), None);
    }

    #[test]
    fn gnome_font_settings_parse() {
        assert_eq!(
            FontAntialiasing::parse("none"),
            Some(FontAntialiasing::None)
        );
        assert_eq!(
            FontAntialiasing::parse("grayscale"),
            Some(FontAntialiasing::Grayscale)
        );
        assert_eq!(
            FontAntialiasing::parse("rgba"),
            Some(FontAntialiasing::Rgba)
        );
        assert_eq!(FontAntialiasing::parse("subpixel"), None);
        assert_eq!(SubpixelOrder::parse("rgb"), Some(SubpixelOrder::Rgb));
        assert_eq!(SubpixelOrder::parse("bgr"), Some(SubpixelOrder::Bgr));
        assert_eq!(SubpixelOrder::parse("vrgb"), Some(SubpixelOrder::Vrgb));
        assert_eq!(SubpixelOrder::parse("vbgr"), Some(SubpixelOrder::Vbgr));
        assert_eq!(SubpixelOrder::parse("rgba"), None);
    }

    #[test]
    fn invalid_setting_change_does_not_end_the_stream() {
        use futures::{StreamExt, stream};

        let changes = stream::iter([
            Ok(24i32),
            Err(ashpd::Error::ParseError("cursor-size")),
            Ok(48),
        ]);
        let changes = super::valid_setting_changes(changes, "cursor-size");
        let received = async_io::block_on(changes.collect::<Vec<_>>());
        assert!(matches!(received.as_slice(), [Ok(24), Ok(48)]));
    }

    #[test]
    fn only_rgb_subpixel_antialiasing_renders_subpixel() {
        use SubpixelOrder::{Bgr, Rgb, Vbgr, Vrgb};

        assert_eq!(
            text_rendering_mode(FontAntialiasing::Rgba, Rgb),
            SystemTextRenderingMode::Subpixel
        );
        for order in [Bgr, Vrgb, Vbgr] {
            assert_eq!(
                text_rendering_mode(FontAntialiasing::Rgba, order),
                SystemTextRenderingMode::Grayscale,
                "{order:?}"
            );
        }
        for antialiasing in [FontAntialiasing::None, FontAntialiasing::Grayscale] {
            for order in [Rgb, Bgr, Vrgb, Vbgr] {
                assert_eq!(
                    text_rendering_mode(antialiasing, order),
                    SystemTextRenderingMode::Grayscale,
                    "{antialiasing:?} {order:?}"
                );
            }
        }
    }

    const PRIVATE_BUS_ENV: &str = "GPUI_TEST_SETTINGS_BUS";

    /// The portal is found on the session bus, so this runs in a child process with a private one.
    #[test]
    fn settings_changed_during_the_first_read_are_not_missed() {
        if std::env::var_os(PRIVATE_BUS_ENV).is_some() {
            check_settings_changed_during_the_first_read();
            return;
        }
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, module)| module);
        let test_name = format!("{module}::settings_changed_during_the_first_read_are_not_missed");
        #[allow(
            clippy::disallowed_methods,
            reason = "the test thread has nothing else to do while the child runs"
        )]
        let output = gpui_util::new_std_command("dbus-run-session")
            .arg("--")
            .arg(std::env::current_exe().expect("current test executable"))
            .args(["--exact", &test_name, "--nocapture"])
            .env(PRIVATE_BUS_ENV, "1")
            .output()
            .expect("run the test on a private bus");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A portal whose settings change right after they are read.
    struct ChangingPortal;

    #[ashpd::zbus::interface(name = "org.freedesktop.portal.Settings", crate = "ashpd::zbus")]
    impl ChangingPortal {
        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            2
        }

        async fn read(
            &self,
            #[zbus(connection)] connection: &Connection,
            namespace: String,
            key: String,
        ) -> fdo::Result<OwnedVariant> {
            let (before, after) = match key.as_str() {
                "color-scheme" => (Variant::from(2u32), Variant::from(1u32)),
                "cursor-theme" => (Variant::from("Adwaita"), Variant::from("Yaru")),
                "cursor-size" => (Variant::from(24i32), Variant::from(48i32)),
                "button-layout" => (Variant::from(":close"), Variant::from("close:")),
                "text-scaling-factor" => (Variant::from(1f64), Variant::from(2f64)),
                _ => return Err(fdo::Error::Failed("no such setting".into())),
            };
            connection
                .emit_signal(
                    None::<&str>,
                    PORTAL_PATH,
                    "org.freedesktop.portal.Settings",
                    "SettingChanged",
                    &(&namespace, &key, after),
                )
                .await?;
            before
                .try_to_owned()
                .map_err(|error| fdo::Error::Failed(error.to_string()))
        }
    }

    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

    fn check_settings_changed_during_the_first_read() {
        let _portal = async_io::block_on(
            ashpd::zbus::connection::Builder::session()
                .serve_at(PORTAL_PATH, ChangingPortal)
                .name("org.freedesktop.portal.Desktop")
                .build(),
        )
        .expect("serve the portal");

        let mut event_loop = calloop::EventLoop::<BTreeMap<_, _>>::try_new().unwrap();
        let (common, _main, _power) = crate::linux::LinuxCommon::new(event_loop.get_signal());
        let source = XDPEventSource::new(&common.foreground_executor.background_executor());
        event_loop
            .handle()
            .insert_source(source, |event, _, settings| {
                let (name, value) = match event {
                    Event::WindowAppearance(appearance) => {
                        ("appearance", format!("{appearance:?}"))
                    }
                    Event::CursorTheme(theme) => ("cursor theme", theme),
                    Event::CursorSize(size) => ("cursor size", size.to_string()),
                    Event::ButtonLayout(layout) => ("button layout", layout),
                    Event::TextScaleFactor(scale) => ("text scale", scale.to_string()),
                    Event::TextRenderingMode(mode) => ("text rendering", format!("{mode:?}")),
                };
                settings.insert(name, value);
            })
            .unwrap();

        let latest = BTreeMap::from(
            [
                ("appearance", "Dark"),
                ("button layout", "close:"),
                ("cursor size", "48"),
                ("cursor theme", "Yaru"),
                ("text scale", "2"),
            ]
            .map(|(name, value)| (name, value.to_owned())),
        );
        let mut settings = BTreeMap::new();
        for _ in 0..1000 {
            if settings == latest {
                break;
            }
            event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut settings)
                .unwrap();
        }
        assert_eq!(settings, latest);
    }
}
