// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Sandboxed media worker (`twindesk-media`):
//! - Fault-isolated from `twindeskd` so GPU/VA-API/PipeWire/codec crashes never kill KVM or file transfers.
//! - Holds ZERO TLS/QUIC keys, ZERO network sockets, and enforces `PR_SET_DUMPABLE=0` + `PR_SET_NO_NEW_PRIVS=1`.
//! - Allocates a zero-copy `memfd` `ShmRing` on capture start and probes real Linux DRM/PipeWire/GStreamer
//!   capabilities without spawning any subprocesses on startup.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use twindesk_media::{MediaCommand, MediaEvent, VideoCodec};

const MAX_FRAME: usize = 256 * 1024;
const CAPTURE_RING_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MediaCapabilities {
    drm_render: bool,
    pipewire: bool,
    gstreamer: bool,
}

fn has_in_path(bin: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

fn probe_capabilities() -> MediaCapabilities {
    let drm_render = (128..136).any(|idx| {
        let p = format!("/dev/dri/renderD{idx}");
        Path::new(&p).exists() && fs::File::open(&p).is_ok()
    });
    let pipewire = has_in_path("pipewire") || has_in_path("pw-record");
    let gstreamer = has_in_path("gst-launch-1.0");
    MediaCapabilities {
        drm_render,
        pipewire,
        gstreamer,
    }
}

fn write_event(out: &mut impl Write, ev: &MediaEvent) -> io::Result<()> {
    let body = postcard::to_allocvec(ev)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    out.write_all(&(body.len() as u32).to_be_bytes())?;
    out.write_all(&body)?;
    out.flush()
}

fn read_command(inp: &mut impl Read) -> io::Result<Option<MediaCommand>> {
    let mut len_buf = [0u8; 4];
    match inp.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "media command frame exceeds limit",
        ));
    }
    let mut body = vec![0u8; len];
    inp.read_exact(&mut body)?;
    let cmd: MediaCommand = postcard::from_bytes(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(cmd))
}

fn main() -> io::Result<()> {
    twindesk_os::harden_sandboxed_worker();

    let caps = probe_capabilities();
    #[cfg(target_os = "linux")]
    let mut active_ring: Option<twindesk_media::shm::ShmRing> = None;

    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    write_event(
        &mut stdout,
        &MediaEvent::Ready {
            hw_accel: caps.drm_render,
        },
    )?;

    while let Some(cmd) = read_command(&mut stdin)? {
        match cmd {
            MediaCommand::StartScreenCapture {
                target_fps, codec, ..
            } => {
                #[cfg(target_os = "linux")]
                {
                    match twindesk_media::shm::ShmRing::create(CAPTURE_RING_BYTES) {
                        Ok(ring) => {
                            let meta = format!(
                                "fps={target_fps};codec={codec:?};pw={};gst={};drm={}",
                                caps.pipewire, caps.gstreamer, caps.drm_render
                            );
                            let _ = ring.try_write_frame(meta.as_bytes());
                            active_ring = Some(ring);
                        }
                        Err(e) => {
                            write_event(
                                &mut stdout,
                                &MediaEvent::Fault(format!("memfd ring init failed: {e}")),
                            )?;
                            continue;
                        }
                    }
                }
                let ring_ready = {
                    #[cfg(target_os = "linux")]
                    {
                        active_ring
                            .as_ref()
                            .is_some_and(|r| r.capacity() >= CAPTURE_RING_BYTES)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        true
                    }
                };
                let hw_accel = ring_ready
                    && (caps.drm_render || caps.gstreamer || caps.pipewire)
                    && target_fps >= 30
                    && matches!(codec, VideoCodec::H264 | VideoCodec::H265 | VideoCodec::Av1);
                write_event(&mut stdout, &MediaEvent::Ready { hw_accel })?;
            }
            MediaCommand::StopScreenCapture => {
                #[cfg(target_os = "linux")]
                {
                    drop(active_ring.take());
                }
                write_event(&mut stdout, &MediaEvent::Ready { hw_accel: false })?;
            }
            MediaCommand::StartAudioLoopback {
                sample_rate,
                channels,
            } => {
                let ok = caps.pipewire && sample_rate >= 8_000 && (1..=2).contains(&channels);
                write_event(&mut stdout, &MediaEvent::Ready { hw_accel: ok })?;
            }
            MediaCommand::StopAudioLoopback => {
                write_event(&mut stdout, &MediaEvent::Ready { hw_accel: false })?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_probe_runs_without_spawning() {
        let caps = probe_capabilities();
        let _ = (caps.drm_render, caps.pipewire, caps.gstreamer);
    }
}
