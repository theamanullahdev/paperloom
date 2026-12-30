//! The Wayland desktop. While the wallpaper plays there is nothing to do
//! here: the player has its own background surfaces (`playing::wayland`),
//! and Wayland tells no program about another's windows, so there are no
//! pause triggers to look for either.
//!
//! When the player ends for a pause (or because the wallpaper is a still
//! picture) this puts the pictures it handed over on surfaces of the
//! engine's own, just before the player's go. The compositor keeps its own
//! copy of each, so nothing of them stays in this process. They are taken
//! off again once a player has drawn its first frame.

use std::error::Error;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::time::Instant;

use paperloom_common::{log, Settings};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_buffer, wl_output, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};

use crate::host::{Desktop, Heard};
use crate::playing::{target_name, SCREENS};
use crate::remote::Mpv;

pub struct Wayland {
    stills: Option<(Connection, EventQueue<Stills>, Stills)>,
}

impl Wayland {
    /// Fails if this compositor has no way to show a wallpaper.
    pub fn open() -> Result<(Self, Mpv), Box<dyn Error>> {
        drop(Stills::connect()?);
        Ok((Self { stills: None }, Mpv::new(vec!["wayland".into()])))
    }
}

impl Desktop for Wayland {
    fn fd(&self) -> Option<RawFd> {
        self.stills.as_ref().map(|(conn, ..)| conn.as_fd().as_raw_fd())
    }

    fn dispatch(&mut self, mpv: &Mpv, _settings: &Settings) -> Result<Heard, Box<dyn Error>> {
        let Some((conn, queue, stills)) = &mut self.stills else { return Ok(Heard::default()) };
        if let Some(guard) = conn.prepare_read() {
            match guard.read() {
                Err(wayland_client::backend::WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                result => {
                    result?;
                }
            }
        }
        queue.dispatch_pending(stills)?;
        conn.flush()?;
        if stills.outdated {
            // A screen came, went or changed size: only a player can draw for it.
            stills.outdated = false;
            mpv.redraw();
        }
        Ok(Heard::default())
    }

    fn check(&mut self, mpv: &Mpv, settings: &Settings) -> Option<String> {
        let target = target_name(settings.screen_target);
        if mpv.get_property::<String>(SCREENS).ok().as_deref() != Some(target) {
            let _ = mpv.set_property(SCREENS, target);
            mpv.redraw();
        }
        None
    }

    fn watch(&mut self, _mpv: &Mpv) -> Option<Instant> {
        None
    }

    fn can_keep(&self) -> bool {
        true
    }

    fn keep(&mut self, pictures: Vec<(String, OwnedFd)>) -> bool {
        let shown = Stills::connect().and_then(|(conn, mut queue, mut stills)| {
            stills.show(&mut queue, pictures)?;
            Ok((conn, queue, stills))
        });
        match shown {
            Ok(shown) => {
                self.stills = Some(shown);
                true
            }
            Err(err) => {
                log::warn(&format!("couldn't keep the picture without a player: {err}"));
                false
            }
        }
    }

    fn shown(&mut self, mpv: &Mpv) {
        self.stills = None;
        log::info(&format!("picture is on screen ({})", crate::player::output(mpv)));
    }

    fn close(&mut self) {
        self.stills = None;
    }
}

/// One screen's picture.
struct Still {
    layer: LayerSurface,
    buffer: Option<wl_buffer::WlBuffer>,
    /// In the compositor's units.
    size: (u32, u32),
    shown: bool,
}

struct Stills {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: wl_shm::WlShm,
    screens: Vec<Still>,
    outdated: bool,
}

type Connected = (Connection, EventQueue<Stills>, Stills);

impl Stills {
    fn connect() -> Result<Connected, Box<dyn Error>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<Self>(&conn)?;
        let qh = queue.handle();
        let mut stills = Self {
            registry_state: RegistryState::new(&globals),
            output_state: OutputState::new(&globals, &qh),
            compositor: CompositorState::bind(&globals, &qh).map_err(|err| format!("wl_compositor not available: {err}"))?,
            layer_shell: LayerShell::bind(&globals, &qh).map_err(|err| format!("wlr-layer-shell not available: {err}"))?,
            shm: globals.bind(&qh, 1..=1, ()).map_err(|err| format!("wl_shm not available: {err}"))?,
            screens: Vec::new(),
            outdated: false,
        };
        // The second one is for what the screens say about themselves.
        queue.roundtrip(&mut stills)?;
        queue.roundtrip(&mut stills)?;
        Ok((conn, queue, stills))
    }

    /// Puts each picture on the screen it was drawn for and waits until the
    /// compositor has them all.
    fn show(&mut self, queue: &mut EventQueue<Self>, pictures: Vec<(String, OwnedFd)>) -> Result<(), Box<dyn Error>> {
        let qh = queue.handle();
        for (about, file) in pictures {
            let mut words = about.splitn(4, ' ');
            let mut number = || words.next().and_then(|word| word.parse::<i32>().ok()).filter(|number| *number > 0).ok_or("a picture without a size");
            let (width, height, scale) = (number()?, number()?, number()?);
            let name = words.next().unwrap_or_default();
            let output = self.output_state.outputs().find(|output| self.output_state.info(output).is_some_and(|info| info.name.unwrap_or(info.model) == name));
            let output = output.ok_or("the screen is gone")?;

            let pool = self.shm.create_pool(file.as_fd(), width * height * 4, &qh, ());
            let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Xrgb8888, &qh, ());
            pool.destroy();

            let surface = self.compositor.create_surface(&qh);
            if let Ok(nowhere) = Region::new(&self.compositor) {
                surface.set_input_region(Some(nowhere.wl_region()));
            }
            if scale > 1 {
                surface.set_buffer_scale(scale);
            }
            let layer = self.layer_shell.create_layer_surface(&qh, surface, Layer::Background, Some("paperloom"), Some(&output));
            layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_size(0, 0);
            layer.commit();
            self.screens.push(Still { layer, buffer: Some(buffer), size: ((width / scale) as u32, (height / scale) as u32), shown: false });
        }
        // One for the sizes, one for the pictures.
        queue.roundtrip(self)?;
        queue.roundtrip(self)?;
        if self.screens.is_empty() || self.screens.iter().any(|screen| !screen.shown) {
            return Err("the compositor didn't take the picture".into());
        }
        self.outdated = false;
        Ok(())
    }
}

impl LayerShellHandler for Stills {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.screens.retain(|screen| screen.layer.wl_surface() != layer.wl_surface());
        self.outdated = true;
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        let Some(screen) = self.screens.iter_mut().find(|screen| screen.layer.wl_surface() == layer.wl_surface()) else { return };
        if screen.shown {
            // It has to be answered; a new size also needs a new picture.
            layer.commit();
            self.outdated |= configure.new_size != screen.size;
            return;
        }
        if configure.new_size == screen.size {
            layer.wl_surface().attach(screen.buffer.as_ref(), 0, 0);
            layer.wl_surface().damage(0, 0, i32::MAX, i32::MAX);
            layer.commit();
            screen.shown = true;
        }
    }
}

/// The compositor has made its own copy: ours can go.
impl Dispatch<wl_buffer::WlBuffer, ()> for Stills {
    fn event(state: &mut Self, buffer: &wl_buffer::WlBuffer, event: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = event {
            for screen in state.screens.iter_mut().filter(|screen| screen.buffer.as_ref() == Some(buffer)) {
                screen.buffer = None;
            }
            buffer.destroy();
        }
    }
}

impl OutputHandler for Stills {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outdated = true;
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outdated = true;
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outdated = true;
    }
}

impl CompositorHandler for Stills {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

delegate_registry!(Stills);
delegate_noop!(Stills: ignore wl_shm::WlShm);
delegate_noop!(Stills: wl_shm_pool::WlShmPool);

impl ProvidesRegistryState for Stills {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(Stills);
