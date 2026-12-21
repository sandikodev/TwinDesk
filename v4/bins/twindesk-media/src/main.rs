// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Sandboxed media worker (`twindesk-media`):
//! - Fault-isolated from `twindeskd` so GPU/VA-API/PipeWire/codec crashes never kill KVM or file transfers.
//! - Holds ZERO TLS/QUIC keys, ZERO network sockets, and enforces `PR_SET_DUMPABLE=0` + `PR_SET_NO_NEW_PRIVS=1`.
//! - Communicates strictly via length-prefixed `postcard` frames (`MediaCommand` / `MediaEvent`) on stdin/stdout.

use std::io::{self, Read, Write};

use twindesk_media::{MediaCommand, MediaEvent};

const MAX_FRAME: usize = 256 * 1024;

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

    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    write_event(&mut stdout, &MediaEvent::Ready { hw_accel: false })?;

    while let Some(cmd) = read_command(&mut stdin)? {
        match cmd {
            MediaCommand::StartScreenCapture {
                target_fps, codec, ..
            } => {
                // Phase 4 hooks PipeWire DMA-BUF / DXGI / ScreenCaptureKit + webrtc-sys/GStreamer here.
                write_event(
                    &mut stdout,
                    &MediaEvent::Ready {
                        hw_accel: target_fps >= 30 && matches!(codec, twindesk_media::VideoCodec::H264 | twindesk_media::VideoCodec::H265 | twindesk_media::VideoCodec::Av1),
                    },
                )?;
            }
            MediaCommand::StopScreenCapture
            | MediaCommand::StartAudioLoopback { .. }
            | MediaCommand::StopAudioLoopback => {
                write_event(&mut stdout, &MediaEvent::Ready { hw_accel: false })?;
            }
        }
    }
    Ok(())
}
