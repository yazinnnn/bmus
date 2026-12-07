//! 弹幕引擎：视频弹幕（XML 分段拉取）+ 直播弹幕（WebSocket + zlib/brotli）。
//!
//! 两者都跑在独立线程里，通过 mpsc 把解析好的行丢给 TUI，避免阻塞界面。

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::Api;
use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmKind {
    Danmu,
    Gift,
    SuperChat,
    Rank,
}

#[derive(Debug, Clone)]
pub struct DmLine {
    /// 视频内时间点（秒）；直播为 0
    pub at: f64,
    pub user: String,
    pub text: String,
    pub color: u32,
    pub mode: u8,
    pub kind: DmKind,
    /// 字号：18 小 / 25 标准 / 36 大（终端里用 DIM / 普通 / BOLD 近似）
    pub font_size: u32,
}

impl DmLine {
    fn new(at: f64, user: &str, text: &str, color: u32, mode: u8, kind: DmKind) -> Self {
        Self {
            at,
            user: user.to_string(),
            text: text.to_string(),
            color,
            mode,
            kind,
            font_size: 25,
        }
    }
}

/// 弹幕墙上的一条弹幕：已分配轨道与生命周期
#[derive(Debug, Clone)]
pub struct WallItem {
    pub at: f64,
    pub end: f64,
    pub lane: usize,
    pub text: String,
    pub color: u32,
    pub mode: u8,
    pub font_size: u32,
}

/// 把弹幕行转成带轨道的弹幕墙项。
/// mode: 1/2/3 滚动、4 底部、5 顶部、6 逆向、7/8/9 高级（降级为滚动）。
pub fn build_wall_items(lines: &[DmLine], max_lanes: usize, view_width: f64) -> Vec<WallItem> {
    const SCROLL_SPEED: f64 = 30.0; // cells/sec（按实际列宽）
    const STATIC_LIFE: f64 = 3.0;   // 顶部/底部停留秒数
    let max_lanes = max_lanes.max(1);

    // 短时间内相同文本的刷屏弹幕去重（保留先到的），避免整屏重复字
    let mut dedup: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let lines: Vec<&DmLine> = lines
        .iter()
        .filter(|l| {
            match dedup.get(&l.text) {
                Some(&last) if l.at - last < 6.0 => false,
                _ => {
                    dedup.insert(l.text.clone(), l.at);
                    true
                }
            }
        })
        .collect();

    // 0 滚动 1 顶部 2 底部 3 逆向
    let mut groups: [Vec<WallItem>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for l in lines {
        let w = unicode_width::UnicodeWidthStr::width(l.text.as_str()).max(1) as f64 + 1.0;
        let (g, life) = match l.mode {
            5 | 2 => (1, STATIC_LIFE), // 顶部弹幕；直播礼物/SC(mode=2) 也固定顶部更醒目
            4 => (2, STATIC_LIFE),
            6 => (3, (view_width + w) / SCROLL_SPEED),
            _ => (0, (view_width + w) / SCROLL_SPEED),
        };
        groups[g].push(WallItem {
            at: l.at,
            end: l.at + life,
            lane: 0,
            text: l.text.clone(),
            color: l.color,
            mode: l.mode,
            font_size: l.font_size,
        });
    }
    for g in &mut groups {
        g.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
        let mut ends: Vec<f64> = Vec::with_capacity(max_lanes);
        let mut kept = Vec::with_capacity(g.len());
        for item in g.drain(..) {
            // 找一条已经空闲的轨道
            let free = ends.iter().enumerate().find(|(_, e)| **e <= item.at).map(|(i, _)| i);
            let lane = match free {
                Some(i) => {
                    ends[i] = item.end;
                    i
                }
                None if ends.len() < max_lanes => {
                    ends.push(item.end);
                    ends.len() - 1
                }
                None => {
                    // 所有轨道都忙：丢弃这条弹幕，保证同轨道不重叠
                    continue;
                }
            };
            let mut it = item;
            it.lane = lane;
            kept.push(it);
        }
        *g = kept;
    }
    let mut out = Vec::new();
    for g in groups {
        out.extend(g);
    }
    out.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
    out
}

pub enum DmEvent {
    /// 新弹幕（视频按 360s 一段陆续到达）
    Lines(Vec<DmLine>),
    /// 状态/错误提示
    Note(String),
    /// 连接结束
    End,
}

// ---------------- 视频弹幕 ----------------

/// 视频弹幕线程：优先用网页播放器的 seg.so（protobuf，360s/段），失败再退回 list.so
pub fn spawn_video(
    cfg: Config,
    cid: i64,
    aid: i64,
    duration: u64,
    tx: Sender<DmEvent>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let api = match Api::new(&cfg) {
            Ok(a) => a,
            Err(e) => {
                let _ = tx.send(DmEvent::Note(format!("弹幕初始化失败: {}", e)));
                return;
            }
        };
        // 长回放可能几十段；上限 240 段（24h）。按序拉取，先到的先显示
        let segs = ((duration.max(1) + 359) / 360).clamp(1, 240) as u32;
        let mut seen: std::collections::HashSet<(i64, String)> = std::collections::HashSet::new();
        let mut prev_digest = String::new();
        let mut got_any = false;
        let mut had_error = false;
        let mut empty_streak = 0u32;
        for seg in 1..=segs {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            match api.dm_seg(cid, aid, seg) {
                Ok(buf) => {
                    let parsed = parse_video_seg(&buf);
                    if parsed.is_empty() {
                        // 中间偶尔有空的 360s 段；连续空太多就认为没有弹幕，别再空翻
                        empty_streak += 1;
                        if empty_streak >= 5 {
                            break;
                        }
                        continue;
                    }
                    empty_streak = 0;
                    // 服务端偶尔忽略 segment_index：连续两段完全相同就停
                    let digest = format!("{:x}", md5::compute(&buf));
                    if digest == prev_digest {
                        break;
                    }
                    prev_digest = digest;
                    let mut fresh = Vec::new();
                    for l in parsed {
                        let key = ((l.at * 1000.0).round() as i64, l.text.clone());
                        if seen.insert(key) {
                            fresh.push(l);
                        }
                    }
                    if !fresh.is_empty() {
                        got_any = true;
                        fresh.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
                        let _ = tx.send(DmEvent::Lines(fresh));
                    }
                }
                Err(e) => {
                    had_error = true;
                    if !got_any && seg == 1 {
                        let _ = tx.send(DmEvent::Note(format!("弹幕拉取失败: {}", e)));
                    }
                }
            }
        }
        // 兜底：seg.so 全空/不可用时退回旧的 list.so（会截断，但总比没有强）
        if !got_any {
            match api.dm_xml(cid, aid, 1) {
                Ok(xml) => {
                    let mut fresh = Vec::new();
                    for l in parse_video_xml(&xml) {
                        let key = (l.at as i64, l.text.clone());
                        if seen.insert(key) {
                            fresh.push(l);
                        }
                    }
                    if !fresh.is_empty() {
                        got_any = true;
                        fresh.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
                        let _ = tx.send(DmEvent::Lines(fresh));
                    }
                }
                Err(e) => {
                    if !had_error {
                        had_error = true;
                        let _ = tx.send(DmEvent::Note(format!("弹幕拉取失败: {}", e)));
                    }
                }
            }
        }
        if !got_any && !had_error {
            // 有些视频（手动上传的回放、第三方“弹幕版”）根本没有弹幕池；
            // “弹幕版”的弹幕是烧录进画面的，不是可加载的数据。明确提示，避免看成加载失败。
            let _ = tx.send(DmEvent::Note(
                "无弹幕数据（该视频没有弹幕池；弹幕版的弹幕已烧录在画面里）".into(),
            ));
        }
        let _ = tx.send(DmEvent::End);
    })
}

/// `<d p="时间,模式,字号,颜色,...">文本</d>`
pub fn parse_video_xml(xml: &str) -> Vec<DmLine> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<d p=\"") {
        // `<d p="` 共 6 个字符；原来写 7 会吃掉时间戳首位（231.861 → 31.861）
        let after = &rest[pos + 6..];
        let (attr, tail) = match after.find("\">") {
            Some(e) => (&after[..e], &after[e + 2..]),
            None => break,
        };
        let (body, next) = match tail.find("</d>") {
            Some(e) => (&tail[..e], &tail[e + 4..]),
            None => break,
        };
        rest = next;

        let fields: Vec<&str> = attr.split(',').collect();
        let at: f64 = fields.first().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let mode: u8 = fields.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
        // 7 高级 / 8 代码 / 9 BAS 弹幕的正文是脚本/JSON，不是可读文字，终端无法还原，直接跳过
        if matches!(mode, 7 | 8 | 9) {
            continue;
        }
        let font_size: u32 = fields.get(2).and_then(|s| s.parse().ok()).unwrap_or(25);
        let color: u32 = fields.get(3).and_then(|s| s.parse().ok()).unwrap_or(0xFFFFFF);
        let text = unescape(body);
        if text.trim().is_empty() {
            continue;
        }
        // 视频弹幕没有用户名，B 站 XML 里也没有；用空串占位
        let mut line = DmLine::new(at, "", &text, color, mode, DmKind::Danmu);
        line.font_size = font_size;
        out.push(line);
    }
    out
}

// ---------------- seg.so protobuf ----------------

enum PbVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn read_varint(buf: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *buf.get(*i)?;
        *i += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

fn pb_fields(buf: &[u8]) -> Vec<(u32, PbVal<'_>)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < buf.len() {
        let key = match read_varint(buf, &mut i) {
            Some(k) => k,
            None => break,
        };
        let field = (key >> 3) as u32;
        match key & 7 {
            0 => match read_varint(buf, &mut i) {
                Some(v) => out.push((field, PbVal::Varint(v))),
                None => break,
            },
            2 => {
                let len = match read_varint(buf, &mut i) {
                    Some(l) => l as usize,
                    None => break,
                };
                let end = match i.checked_add(len) {
                    Some(e) if e <= buf.len() => e,
                    _ => break,
                };
                out.push((field, PbVal::Bytes(&buf[i..end])));
                i = end;
            }
            1 => {
                if i + 8 > buf.len() {
                    break;
                }
                i += 8;
            }
            5 => {
                if i + 4 > buf.len() {
                    break;
                }
                i += 4;
            }
            _ => break,
        }
    }
    out
}

/// 解析 seg.so 的 `DmSegMobileReply`（protobuf）。
/// `DanmakuElem`: 2=progress(ms) / 3=mode / 4=fontsize / 5=color / 7=content
pub fn parse_video_seg(buf: &[u8]) -> Vec<DmLine> {
    let mut out = Vec::new();
    for (f, v) in pb_fields(buf) {
        if f != 1 {
            continue;
        }
        let elem = match v {
            PbVal::Bytes(b) => b,
            _ => continue,
        };
        let (mut progress, mut mode, mut font_size, mut color, mut text) =
            (0u64, 1u64, 25u64, 0xFFFFFFu64, "");
        for (k, vv) in pb_fields(elem) {
            match (k, vv) {
                (2, PbVal::Varint(x)) => progress = x,
                (3, PbVal::Varint(x)) => mode = x,
                (4, PbVal::Varint(x)) => font_size = x,
                (5, PbVal::Varint(x)) => color = x,
                (7, PbVal::Bytes(b)) => text = std::str::from_utf8(b).unwrap_or(""),
                _ => {}
            }
        }
        // 高级/代码/BAS 弹幕在终端无法还原，跳过
        if matches!(mode, 7 | 8 | 9) {
            continue;
        }
        if text.trim().is_empty() {
            continue;
        }
        let mut line = DmLine::new(
            progress as f64 / 1000.0,
            "",
            text,
            color as u32,
            mode as u8,
            DmKind::Danmu,
        );
        line.font_size = font_size as u32;
        out.push(line);
    }
    out
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

// ---------------- 直播弹幕 ----------------

/// 直播弹幕线程：拿到 token 后连 comet，断线自动重连（复用 token，认证失败才重取）
pub fn spawn_live(
    cfg: Config,
    room: i64,
    tx: Sender<DmEvent>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let api = match Api::new(&cfg) {
            Ok(a) => a,
            Err(e) => {
                let _ = tx.send(DmEvent::Note(format!("弹幕初始化失败: {}", e)));
                return;
            }
        };

        // token + 节点缓存：只在首次 / 认证失败 / 全部节点失败时重新请求
        let mut info: Option<(String, Vec<String>)> = None;
        let mut host_idx = 0usize;
        let mut failures = 0u32;

        while !stop.load(Ordering::Relaxed) {
            if info.is_none() {
                match api.live_danmu_info(room) {
                    Ok(v) => {
                        info = Some(v);
                        host_idx = 0;
                    }
                    Err(e) => {
                        let _ = tx.send(DmEvent::Note(format!("{}", e)));
                        std::thread::sleep(Duration::from_secs(5));
                        continue;
                    }
                }
            }
            let (token, hosts) = info.clone().unwrap();
            let host = hosts[host_idx % hosts.len()].clone();
            let url = format!("wss://{}/sub", host);
            match connect_and_read(&url, &token, room, &cfg, &tx, &stop) {
                Ok(()) => {
                    failures = 0;
                }
                Err(e) => {
                    failures += 1;
                    let _ = tx.send(DmEvent::Note(format!("弹幕连接: {}（{}s 后重连）", e, 3)));
                    // 连续失败视为 token 失效，下次重新取
                    if failures >= 2 {
                        info = None;
                    } else {
                        host_idx += 1;
                    }
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            host_idx += 1;
            std::thread::sleep(Duration::from_millis(500));
        }
        let _ = tx.send(DmEvent::End);
    })
}

fn connect_and_read(
    url: &str,
    token: &str,
    room: i64,
    cfg: &Config,
    tx: &Sender<DmEvent>,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    use tungstenite::stream::MaybeTlsStream;
    use tungstenite::Message;

    let (mut ws, _resp) = tungstenite::connect(url)?;
    // 读超时：让心跳/停止标志能定期检查，避免死连接卡住线程
    match ws.get_mut() {
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(Duration::from_secs(25)));
        }
        MaybeTlsStream::Rustls(s) => {
            let _ = s.sock.set_read_timeout(Some(Duration::from_secs(25)));
        }
        _ => {}
    }

    let buvid = cfg
        .buvid3
        .clone();
    let auth = serde_json::json!({
        "uid": cfg.dede_user_id.parse::<i64>().unwrap_or(0),
        "roomid": room,
        "protover": 3,
        "platform": "web",
        "type": 2,
        "key": token,
        "buvid": buvid,
    });
    ws.send(Message::Binary(pack(7, auth.to_string().as_bytes())))?;

    let mut last_hb = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            return Ok(());
        }
        match ws.read() {
            Ok(Message::Binary(data)) => {
                let mut lines = Vec::new();
                let mut sys = String::new();
                parse_packet(&data, &mut lines, &mut sys);
                if !lines.is_empty() {
                    let _ = tx.send(DmEvent::Lines(lines));
                }
                if !sys.is_empty() {
                    let _ = tx.send(DmEvent::Note(sys));
                }
            }
            Ok(Message::Text(t)) => {
                let mut lines = Vec::new();
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    parse_json(&v, &mut lines);
                }
                if !lines.is_empty() {
                    let _ = tx.send(DmEvent::Lines(lines));
                }
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if last_hb.elapsed() >= Duration::from_secs(25) {
                    let _ = ws.send(Message::Binary(pack(2, b"[object Object]")));
                    last_hb = Instant::now();
                }
                continue;
            }
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                return Ok(())
            }
            Err(e) => return Err(anyhow!("{}", e)),
        }
        if last_hb.elapsed() >= Duration::from_secs(25) {
            let _ = ws.send(Message::Binary(pack(2, b"[object Object]")));
            last_hb = Instant::now();
        }
    }
}

fn pack(op: u32, body: &[u8]) -> Vec<u8> {
    let total = 16 + body.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes()); // 包长
    out.extend_from_slice(&16u16.to_be_bytes()); // 头长
    out.extend_from_slice(&1u16.to_be_bytes()); // 版本
    out.extend_from_slice(&op.to_be_bytes()); // 操作
    out.extend_from_slice(&1u32.to_be_bytes()); // 序号
    out.extend_from_slice(body);
    out
}

/// 逐层拆包：ver=2 走 zlib，ver=3 走 brotli，拆完再解析 JSON
fn parse_packet(data: &[u8], out: &mut Vec<DmLine>, sys: &mut String) {
    if data.len() < 16 {
        return;
    }
    let total = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let ver = u16::from_be_bytes([data[6], data[7]]);
    let op = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
    let body = &data[16..total.min(data.len())];

    match op {
        8 => {
            let t = String::from_utf8_lossy(body).to_string();
            if !t.contains("\"code\":0") {
                *sys = format!("弹幕认证失败: {}", t);
            }
        }
        5 => match ver {
            2 => {
                if let Ok(d) = zlib_decompress(body) {
                    split_nested(&d, out, sys);
                }
            }
            3 => {
                if let Ok(d) = brotli_decompress(body) {
                    split_nested(&d, out, sys);
                }
            }
            _ => {
                // 未压缩：body 里还可能串着多个 16 字节头的小包
                split_nested(body, out, sys);
            }
        },
        _ => {}
    }
}

/// 一层解压后可能仍然包含多个带包头的小包
fn split_nested(mut buf: &[u8], out: &mut Vec<DmLine>, sys: &mut String) {
    let mut guard = 0;
    while buf.len() >= 16 && guard < 2000 {
        guard += 1;
        let tot = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if tot < 16 || tot > buf.len() {
            break;
        }
        let ver = u16::from_be_bytes([buf[6], buf[7]]);
        let op = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let body = &buf[16..tot];
        if ver == 2 || ver == 3 {
            if let Ok(d) = if ver == 2 {
                zlib_decompress(body)
            } else {
                brotli_decompress(body)
            } {
                split_nested(&d, out, sys);
            }
        } else if op == 5 {
            if let Ok(v) = serde_json::from_slice::<Value>(body) {
                parse_json(&v, out);
            }
        } else if op == 8 {
            let t = String::from_utf8_lossy(body).to_string();
            if !t.contains("\"code\":0") {
                *sys = format!("弹幕认证失败: {}", t);
            }
        }
        buf = &buf[tot..];
    }
}

fn zlib_decompress(b: &[u8]) -> Result<Vec<u8>> {
    let mut d = flate2::read::ZlibDecoder::new(b);
    let mut out = Vec::new();
    d.read_to_end(&mut out)?;
    Ok(out)
}

fn brotli_decompress(b: &[u8]) -> Result<Vec<u8>> {
    let mut d = brotli::Decompressor::new(b, 4096);
    let mut out = Vec::new();
    d.read_to_end(&mut out)?;
    Ok(out)
}

fn parse_json(v: &Value, out: &mut Vec<DmLine>) {
    let cmd = v["cmd"].as_str().unwrap_or("");
    if cmd.starts_with("DANMU_MSG") {
        let text = v["info"][1].as_str().unwrap_or("");
        let user = v["info"][2][1].as_str().unwrap_or("");
        let color = v["info"][0][3].as_u64().unwrap_or(0xFF_FF_FF) as u32;
        let mode = v["info"][0][1].as_u64().unwrap_or(1) as u8;
        if !text.trim().is_empty() {
            out.push(DmLine::new(0.0, user, text, color, mode, DmKind::Danmu));
        }
    } else if cmd == "SEND_GIFT" {
        let user = v["data"]["uname"].as_str().unwrap_or("");
        let gift = v["data"]["giftName"].as_str().unwrap_or("礼物");
        let num = v["data"]["num"].as_u64().unwrap_or(1);
        out.push(DmLine::new(
            0.0,
            user,
            &format!("投喂 {} ×{}", gift, num),
            0xFF_C1_07,
            2,
            DmKind::Gift,
        ));
    } else if cmd == "SUPER_CHAT_MESSAGE" {
        let user = v["data"]["user_info"]["uname"].as_str().unwrap_or("");
        let text = v["data"]["message"].as_str().unwrap_or("");
        let price = v["data"]["price"].as_u64().unwrap_or(0);
        out.push(DmLine::new(
            0.0,
            user,
            &format!("[SC ¥{}] {}", price, text),
            0xFF_66_99,
            2,
            DmKind::SuperChat,
        ));
    } else if cmd == "GUARD_BUY" {
        let user = v["data"]["username"].as_str().unwrap_or("");
        let level = match v["data"]["guard_level"].as_u64().unwrap_or(0) {
            1 => "总督",
            2 => "提督",
            _ => "舰长",
        };
        out.push(DmLine::new(
            0.0,
            user,
            &format!("开通{}", level),
            0xFF_8C_00,
            2,
            DmKind::Gift,
        ));
    }
}


#[cfg(test)]
mod wall_tests {
    use super::*;
    #[test]
    fn wall_assigns_lanes_and_modes() {
        let mut lines = Vec::new();
        for i in 0..20 {
            let mut l = DmLine::new(i as f64 * 0.5, "", &format!("弹幕{}", i), 0xFFFFFF, 1, DmKind::Danmu);
            l.font_size = 25;
            lines.push(l);
        }
        lines.push(DmLine::new(1.0, "", "顶部", 0xFF0000, 5, DmKind::Danmu));
        lines.push(DmLine::new(1.0, "", "底部", 0x00FF00, 4, DmKind::Danmu));
        lines.push(DmLine::new(1.0, "", "逆向", 0x0000FF, 6, DmKind::Danmu));
        let items = build_wall_items(&lines, 24, 120.0);
        assert_eq!(items.len(), 23);
        assert!(items.iter().any(|x| x.mode == 5));
        assert!(items.iter().any(|x| x.mode == 4));
        assert!(items.iter().any(|x| x.mode == 6));
        // 同轨道的滚动弹幕不应时间重叠
        let mut scroll: Vec<&WallItem> = items.iter().filter(|x| x.mode == 1).collect();
        scroll.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap());
        let mut last_by_lane = std::collections::HashMap::new();
        for it in scroll {
            if let Some(last) = last_by_lane.get(&it.lane) {
                assert!(it.at >= *last, "lane overlap");
            }
            last_by_lane.insert(it.lane, it.end);
        }
    }
}

#[cfg(test)]
mod time_tests {
    use super::*;
    #[test]
    fn parse_full_timestamp() {
        // 回归测试：`<d p="` 是 6 字符，多跳一位会把 231.861 吃成 31.861
        let xml = r#"<i><d p="231.86100,1,25,16777215,1790831466,0,f2bb6759,2212413707974515456,9">又卖萌</d><d p="9.42000,1,25,16777215,0,0,x,1,9">短</d></i>"#;
        let lines = parse_video_xml(xml);
        let target = lines.iter().find(|l| l.text == "又卖萌").unwrap();
        assert!((target.at - 231.861).abs() < 0.001, "got {}", target.at);
        assert_eq!(crate::api::fmt_time(target.at as u64), "03:51");
        let short = lines.iter().find(|l| l.text == "短").unwrap();
        assert!((short.at - 9.42).abs() < 0.001, "got {}", short.at);
    }
}

#[cfg(test)]
mod seg_tests {
    use super::*;

    fn varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
        out
    }

    fn field(f: u32, wt: u8, payload: &[u8]) -> Vec<u8> {
        let mut o = varint(((f as u64) << 3) | wt as u64);
        if wt == 2 {
            o.extend(varint(payload.len() as u64));
        }
        o.extend_from_slice(payload);
        o
    }

    #[test]
    fn parse_protobuf_seg() {
        let mut elem = Vec::new();
        elem.extend(field(2, 0, &varint(5556))); // progress ms
        elem.extend(field(3, 0, &varint(1))); // mode
        elem.extend(field(4, 0, &varint(25))); // fontsize
        elem.extend(field(5, 0, &varint(0xFFFFFF))); // color
        elem.extend(field(7, 2, b"hello")); // content
        let mut top = Vec::new();
        top.extend(field(1, 2, &elem));
        // 非 1 号字段应忽略
        top.extend(field(2, 0, &varint(1)));

        let lines = parse_video_seg(&top);
        assert_eq!(lines.len(), 1);
        let l = &lines[0];
        assert!((l.at - 5.556).abs() < 1e-6, "at={}", l.at);
        assert_eq!(l.mode, 1);
        assert_eq!(l.font_size, 25);
        assert_eq!(l.color, 0xFFFFFF);
        assert_eq!(l.text, "hello");
    }
}
