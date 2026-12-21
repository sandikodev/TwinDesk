// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-dependency polyglot protocol schema generator from `twindesk-proto` -> Kotlin, Swift, TypeScript.
//! Keeps Android (F-Droid pure Kotlin, zero NDK) & iOS (ReplayKit <50 MB pure Swift) 100% in sync
//! with the Rust protocol constants without multi-ABI UniFFI bloat.
//!
//! Run: cargo run -p twindesk-proto --example codegen -- [--out-dir <dir>]

use std::env;
use std::fs;
use std::path::PathBuf;

use twindesk_proto::{
    DISCOVERY_PORT, IDLE_PING_MS, IDLE_TIMEOUT_MS, MAX_DEVICES, PHONE_GRACE_MS, PING_MS,
    POOL_MAX_HOPS, POOL_SEEN_LIMIT, PORT, PROTOCOL_V1, PROTOCOL_V2, SAS_LABEL, TIMEOUT_MS,
    lane::{EVENTS, HDR, MAX_PACKET, MOVE, PAD, PING, PONG, TAG, VER, WINDOW},
};

fn gen_kotlin() -> String {
    format!(
        r#"// GENERATED FROM twindesk-proto — DO NOT EDIT BY HAND.
package com.twindesk.proto

object ProtoConstants {{
    const val PROTOCOL_V1: Int = {PROTOCOL_V1}
    const val PROTOCOL_V2: Int = {PROTOCOL_V2}
    const val PORT: Int = {PORT}
    const val DISCOVERY_PORT: Int = {DISCOVERY_PORT}
    const val SAS_LABEL: String = "{SAS_LABEL}"
    const val MAX_DEVICES: Int = {MAX_DEVICES}
    const val POOL_SEEN_LIMIT: Int = {POOL_SEEN_LIMIT}
    const val POOL_MAX_HOPS: Int = {POOL_MAX_HOPS}
    const val PHONE_GRACE_MS: Long = {PHONE_GRACE_MS}L
    const val PING_MS: Long = {PING_MS}L
    const val TIMEOUT_MS: Long = {TIMEOUT_MS}L
    const val IDLE_PING_MS: Long = {IDLE_PING_MS}L
    const val IDLE_TIMEOUT_MS: Long = {IDLE_TIMEOUT_MS}L

    object Lane {{
        const val VER: Int = {VER}
        const val HDR: Int = {HDR}
        const val TAG: Int = {TAG}
        const val MAX_PACKET: Int = {MAX_PACKET}
        const val WINDOW: Long = {WINDOW}L
        const val TYPE_PING: Int = {PING}
        const val TYPE_PONG: Int = {PONG}
        const val TYPE_MOVE: Int = {MOVE}
        const val TYPE_EVENTS: Int = {EVENTS}
        const val TYPE_PAD: Int = {PAD}
    }}
}}
"#
    )
}

fn gen_swift() -> String {
    format!(
        r#"// GENERATED FROM twindesk-proto — DO NOT EDIT BY HAND.
import Foundation

public enum ProtoConstants {{
    public static let protocolV1: UInt8 = {PROTOCOL_V1}
    public static let protocolV2: UInt8 = {PROTOCOL_V2}
    public static let port: UInt16 = {PORT}
    public static let discoveryPort: UInt16 = {DISCOVERY_PORT}
    public static let sasLabel: String = "{SAS_LABEL}"
    public static let maxDevices: Int = {MAX_DEVICES}
    public static let poolSeenLimit: Int = {POOL_SEEN_LIMIT}
    public static let poolMaxHops: UInt8 = {POOL_MAX_HOPS}
    public static let phoneGraceMs: UInt64 = {PHONE_GRACE_MS}
    public static let pingMs: UInt64 = {PING_MS}
    public static let timeoutMs: UInt64 = {TIMEOUT_MS}
    public static let idlePingMs: UInt64 = {IDLE_PING_MS}
    public static let idleTimeoutMs: UInt64 = {IDLE_TIMEOUT_MS}

    public enum Lane {{
        public static let ver: UInt8 = {VER}
        public static let hdr: Int = {HDR}
        public static let tag: Int = {TAG}
        public static let maxPacket: Int = {MAX_PACKET}
        public static let window: UInt64 = {WINDOW}
        public static let typePing: UInt8 = {PING}
        public static let typePong: UInt8 = {PONG}
        public static let typeMove: UInt8 = {MOVE}
        public static let typeEvents: UInt8 = {EVENTS}
        public static let typePad: UInt8 = {PAD}
    }}
}}
"#
    )
}

fn gen_typescript() -> String {
    format!(
        r#"// GENERATED FROM twindesk-proto — DO NOT EDIT BY HAND.
export const PROTO = {{
  PROTOCOL_V1: {PROTOCOL_V1},
  PROTOCOL_V2: {PROTOCOL_V2},
  PORT: {PORT},
  DISCOVERY_PORT: {DISCOVERY_PORT},
  SAS_LABEL: "{SAS_LABEL}",
  MAX_DEVICES: {MAX_DEVICES},
  POOL_SEEN_LIMIT: {POOL_SEEN_LIMIT},
  POOL_MAX_HOPS: {POOL_MAX_HOPS},
  PHONE_GRACE_MS: {PHONE_GRACE_MS},
  PING_MS: {PING_MS},
  TIMEOUT_MS: {TIMEOUT_MS},
  IDLE_PING_MS: {IDLE_PING_MS},
  IDLE_TIMEOUT_MS: {IDLE_TIMEOUT_MS},
  LANE: {{
    VER: {VER},
    HDR: {HDR},
    TAG: {TAG},
    MAX_PACKET: {MAX_PACKET},
    WINDOW: {WINDOW},
    TYPE_PING: {PING},
    TYPE_PONG: {PONG},
    TYPE_MOVE: {MOVE},
    TYPE_EVENTS: {EVENTS},
    TYPE_PAD: {PAD},
  }},
}} as const;

export type OsKind = "linux" | "windows" | "mac" | "freebsd" | "android" | "ios";
export type EdgeSide = "left" | "right" | "top" | "bottom";
"#
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let mut out_dir: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        if a == "--out-dir" {
            out_dir = args.next().map(PathBuf::from);
        }
    }

    let kt = gen_kotlin();
    let sw = gen_swift();
    let ts = gen_typescript();

    if let Some(dir) = out_dir {
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("ProtoConstants.kt"), &kt)?;
        fs::write(dir.join("ProtoConstants.swift"), &sw)?;
        fs::write(dir.join("proto.gen.ts"), &ts)?;
        println!(
            "generated Kotlin, Swift, and TypeScript schemas in {}",
            dir.display()
        );
    } else {
        println!(
            "codegen ok: Kotlin ({} B), Swift ({} B), TypeScript ({} B)",
            kt.len(),
            sw.len(),
            ts.len()
        );
    }
    Ok(())
}
