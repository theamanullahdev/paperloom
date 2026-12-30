//! Playing in a window the engine made (X11). mpv makes a window of its own
//! inside it and does all the drawing.

use std::error::Error;

use super::{Order, Talk};
use crate::light::{self, End};
use crate::libmpv::{Error as MpvError, Mpv};
use crate::link;

/// An mpv that draws inside `window` and nowhere else. Left to itself, one
/// that finds no working OpenGL goes on to outputs that do harm here:
///
/// - SDL opens a window of its own.
/// - The one that drives the graphics card without X (DRM) closes file
///   descriptor 0 as it gives up. By then that can be the video, or the X
///   connection of the next mpv, whose loss ends the process. Without a card
///   to open it gives up sooner and closes nothing.
///
/// Naming the OpenGL route instead (`gpu-context`) would make mpv accept
/// software OpenGL, at many times the processor use of plain X11 output.
pub fn new_player(window: u32) -> Result<Mpv, MpvError> {
    Mpv::with_initializer(|init| {
        init.set_property("wid", i64::from(window))?;
        let _ = init.set_property("drm-device", "none"); // absent when mpv is built without DRM
        init.set_property("vo", "gpu,gpu-next,vdpau,xv,vaapi,x11")
    })
}

pub fn run(mut talk: Talk, window: u32) -> Result<(), Box<dyn Error>> {
    let mut stand_in = match light::run(&mut talk, |_| light::x11::X11::open(window))? {
        End::Quit => return Ok(()),
        End::Mpv(output) => output,
    };
    let wake = super::open_wake()?;
    let mpv = new_player(window)?;
    talk.watch(&mpv)?;
    loop {
        if talk.events(&mpv) {
            // mpv draws the first frame just before it says it has begun.
            talk.shown(&mpv);
            drop(stand_in.take());
        }
        while let Some(order) = talk.order(&mpv, true) {
            match order {
                Order::Rest => talk.rested(&mpv),
                Order::Quit => return Ok(()),
                Order::Load | Order::Screens(_) => {}
            }
        }
        if link::wait([Some(talk.fd()), Some(wake)], None)[1] {
            super::clear_wake(wake);
        }
    }
}
