#![forbid(unsafe_code)]
//! Optional Linux AV1 decoder worker. Reads only a bounded local binary IPC
//! protocol, never a media path or network source. Refuses unbounded startup.
use dav1d::{
    Decoder, Error, Picture, PixelLayout, PlanarImageComponent, Settings,
    pixel::{MatrixCoefficients, YUVRange},
};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, BufReader, BufWriter, Read, Write},
    thread,
    time::Duration,
};

const MAX_CONFIG: usize = 1024 * 1024;
const MAX_PACKET: usize = 8 * 1024 * 1024;
const MAX_PIXELS: u32 = 4096 * 2160;
const MAX_SAMPLES: usize = 120_000;
const MAX_PENDING_PICTURES: usize = 64;
const MAX_PTS_NS: u64 = (1 << 53) - 1;
const MAX_AS_BYTES: u64 = 320 * 1024 * 1024;
const MAX_REPLY_PICTURES: usize = 2;
const CONFIG: u8 = 1;
const PACKET: u8 = 2;
const DRAIN: u8 = 3;
const READY: u8 = 0x11;
const ACK: u8 = 0x12;
const FRAME: u8 = 0x13;
const DONE: u8 = 0x14;
const MAGIC: [u8; 4] = *b"RAV1";
const VERSION: u8 = 2;

type R<T> = Result<T, Box<dyn std::error::Error>>;
fn err(message: &str) -> Box<dyn std::error::Error> {
    Box::new(io::Error::new(io::ErrorKind::InvalidData, message))
}
fn read_array<const N: usize>(r: &mut impl Read) -> R<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn read_u8(r: &mut impl Read) -> R<u8> {
    Ok(read_array::<1>(r)?[0])
}
fn read_u32(r: &mut impl Read) -> R<u32> {
    Ok(u32::from_le_bytes(read_array(r)?))
}
fn read_u64(r: &mut impl Read) -> R<u64> {
    Ok(u64::from_le_bytes(read_array(r)?))
}
fn write_u8(w: &mut impl Write, v: u8) -> R<()> {
    w.write_all(&[v])?;
    Ok(())
}
fn write_u32(w: &mut impl Write, v: u32) -> R<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}
fn write_u64(w: &mut impl Write, v: u64) -> R<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}
fn read_bytes(r: &mut impl Read, n: usize, max: usize) -> R<Vec<u8>> {
    if n > max {
        return Err(err("IPC payload exceeds bound"));
    }
    let mut b = Vec::new();
    b.try_reserve_exact(n)?;
    b.resize(n, 0);
    r.read_exact(&mut b)?;
    Ok(b)
}
fn read_len(r: &mut impl Read) -> R<usize> {
    Ok(usize::try_from(read_u32(r)?)?)
}
fn write_len(w: &mut impl Write, n: usize) -> R<()> {
    write_u32(w, u32::try_from(n)?)
}
fn dims(w: u32, h: u32) -> R<u32> {
    if w == 0 || h == 0 || w > 4096 || h > 4096 || w % 2 != 0 || h % 2 != 0 {
        return Err(err("unsupported AV1 dimensions"));
    }
    w.checked_mul(h)
        .filter(|n| *n <= MAX_PIXELS)
        .ok_or_else(|| err("AV1 pixel cap"))
}
fn frame_len(w: u32, h: u32) -> R<usize> {
    let n = usize::try_from(dims(w, h)?)?;
    n.checked_add(n / 2)
        .ok_or_else(|| err("AV1 frame byte overflow"))
}
fn check_config(c: &[u8]) -> R<()> {
    if c.len() < 5
        || c.len() > MAX_CONFIG
        || c[0] != 0x81
        || c[1] >> 5 != 0
        || c[2] & 0x70 != 0
        || c[2] & 0x0c != 0x0c
        || c[3] & 0xe0 != 0
        || (c[3] & 0x10 == 0 && c[3] & 0x0f != 0)
    {
        Err(err("unsupported AV1 configuration"))
    } else {
        Ok(())
    }
}

/// The worker must prove the hard address-space cap is actually applied.
/// It reads only the fixed kernel limits file, not any media path.
#[cfg(target_os = "linux")]
fn verified_limit() -> R<u64> {
    let text = fs::read_to_string("/proc/self/limits")?;
    let line = text
        .lines()
        .find(|x| x.starts_with("Max address space"))
        .ok_or_else(|| err("missing Linux address-space limit"))?;
    let fields: Vec<_> = line.split_whitespace().collect();
    if fields.len() != 6 {
        return Err(err("invalid Linux address-space limit"));
    }
    let soft: u64 = fields[3]
        .parse()
        .map_err(|_| err("worker address space is not bounded"))?;
    let hard: u64 = fields[4]
        .parse()
        .map_err(|_| err("worker address space hard cap is not bounded"))?;
    if soft == 0 || soft > hard || hard > MAX_AS_BYTES {
        return Err(err("AV1 worker address-space cap absent or too high"));
    }
    Ok(soft)
}
#[cfg(not(target_os = "linux"))]
fn verified_limit() -> R<u64> {
    Err(err("AV1 isolation unavailable on platform"))
}

#[cfg(target_os = "linux")]
fn parent_pid() -> R<u32> {
    let text = fs::read_to_string("/proc/self/status")?;
    let line = text
        .lines()
        .find(|line| line.starts_with("PPid:"))
        .ok_or_else(|| err("missing worker parent PID"))?;
    Ok(line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| err("invalid worker parent PID"))?
        .parse()?)
}

#[cfg(target_os = "linux")]
fn watch_parent() -> R<()> {
    let pid = parent_pid()?;
    if pid <= 1 {
        return Err(err("worker has no live browser parent"));
    }
    // If the embedding browser dies without running Drop, stop rather than
    // allowing an orphaned codec process to own memory indefinitely.
    thread::Builder::new()
        .name("av1-parent-watch".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(100));
                if parent_pid().ok() != Some(pid) {
                    std::process::exit(70);
                }
            }
        })?;
    Ok(())
}
#[cfg(not(target_os = "linux"))]
fn watch_parent() -> R<()> {
    Err(err("worker parent watch unavailable"))
}

struct Worker<W: Write> {
    output: W,
    generation: u64,
    width: u32,
    height: u32,
    expected: BTreeMap<u64, u64>,
    previous: Option<u64>,
    count: usize,
    seen: usize,
    reply_pictures: usize,
}
impl<W: Write> Worker<W> {
    fn picture(&mut self, p: Picture) -> R<()> {
        if (p.width(), p.height()) != (self.width, self.height)
            || p.pixel_layout() != PixelLayout::I420
            || p.bit_depth() != 8
            || p.bits_per_component() != Some(dav1d::BitsPerComponent(8))
        {
            return Err(err("unexpected decoded AV1 geometry/format"));
        }
        let id = u64::try_from(p.offset())?;
        let pts = u64::try_from(p.timestamp().ok_or_else(|| err("missing picture PTS"))?)?;
        if self.expected.remove(&id) != Some(pts) || self.previous.is_some_and(|last| pts < last) {
            return Err(err("unexpected picture identity/order"));
        }
        if self.reply_pictures >= MAX_REPLY_PICTURES {
            return Err(err("AV1 reply exceeds two-picture budget"));
        }
        let matrix = match p.matrix_coefficients() {
            MatrixCoefficients::BT709 => 1,
            MatrixCoefficients::Unspecified => 2,
            MatrixCoefficients::BT470BG => 5,
            _ => return Err(err("unsupported AV1 color matrix")),
        };
        let full_range = match p.color_range() {
            YUVRange::Limited => 0,
            YUVRange::Full => 1,
        };
        let len = frame_len(self.width, self.height)?;
        write_u8(&mut self.output, FRAME)?;
        write_u64(&mut self.output, self.generation)?;
        write_u64(&mut self.output, id)?;
        write_u64(&mut self.output, pts)?;
        write_u32(&mut self.output, self.width)?;
        write_u32(&mut self.output, self.height)?;
        write_u8(&mut self.output, matrix)?;
        write_u8(&mut self.output, full_range)?;
        write_len(&mut self.output, len)?;
        // No full RGBA or extra planar copy; send only actual visible rows.
        for (component, w, h) in [
            (PlanarImageComponent::Y, self.width, self.height),
            (PlanarImageComponent::U, self.width / 2, self.height / 2),
            (PlanarImageComponent::V, self.width / 2, self.height / 2),
        ] {
            let (stride, ph) = p.plane_data_geometry(component);
            if stride < w
                || ph != h
                || stride > 16384
                || stride.checked_mul(h).is_none_or(|n| n > MAX_PIXELS * 2)
            {
                return Err(err("invalid AV1 plane stride"));
            }
            let plane = p.plane(component);
            let data = plane.as_ref();
            if data.len()
                != usize::try_from(
                    stride
                        .checked_mul(h)
                        .ok_or_else(|| err("plane size overflow"))?,
                )?
            {
                return Err(err("invalid actual plane bytes"));
            }
            if stride == w {
                // A contiguous plane bypasses the small BufWriter and row copies.
                self.output.write_all(data)?;
            } else {
                for row in data.chunks_exact(stride as usize) {
                    self.output.write_all(&row[..w as usize])?;
                }
            }
        }
        self.count += 1;
        self.reply_pictures += 1;
        self.previous = Some(pts);
        Ok(())
    }
    fn receive(&mut self, d: &mut Decoder) -> R<bool> {
        match d.get_picture() {
            Ok(p) => {
                self.picture(p)?;
                Ok(true)
            }
            Err(Error::Again) => Ok(false),
            Err(e) => Err(Box::new(e)),
        }
    }
    fn submit(
        &mut self,
        d: &mut Decoder,
        data: Vec<u8>,
        id: Option<i64>,
        pts: Option<i64>,
        duration: Option<i64>,
    ) -> R<()> {
        let mut status = d.send_data(data, id, pts, duration);
        for _ in 0..64 {
            match status {
                Ok(()) => {
                    let _ = self.receive(d)?;
                    return Ok(());
                }
                Err(Error::Again) => {
                    let _ = self.receive(d)?;
                    status = d.send_pending_data()
                }
                Err(e) => return Err(Box::new(e)),
            }
        }
        Err(err("AV1 packet progress budget exceeded"))
    }
}
fn worker() -> R<()> {
    let limit = verified_limit()?;
    watch_parent()?;
    let mut r = BufReader::new(io::stdin().lock());
    let w = BufWriter::with_capacity(65536, io::stdout().lock());
    if read_array::<4>(&mut r)? != MAGIC
        || read_u8(&mut r)? != VERSION
        || read_u8(&mut r)? != CONFIG
    {
        return Err(err("invalid worker handshake"));
    }
    let generation = read_u64(&mut r)?;
    let width = read_u32(&mut r)?;
    let height = read_u32(&mut r)?;
    let threads = u32::from(read_u8(&mut r)?);
    if generation == 0 || !(1..=4).contains(&threads) {
        return Err(err("invalid worker generation/threads"));
    }
    let pixels = dims(width, height)?;
    let len = read_len(&mut r)?;
    let config = read_bytes(&mut r, len, MAX_CONFIG)?;
    check_config(&config)?;
    let mut settings = Settings::new();
    settings.set_n_threads(threads);
    settings.set_max_frame_delay(threads.min(2));
    settings.set_frame_size_limit(pixels);
    settings.set_strict_std_compliance(true);
    settings.set_all_layers(false);
    let mut d = Decoder::with_settings(&settings)?;
    let mut state = Worker {
        output: w,
        generation,
        width,
        height,
        expected: BTreeMap::new(),
        previous: None,
        count: 0,
        seen: 0,
        reply_pictures: 0,
    };
    state.submit(&mut d, config[4..].to_vec(), None, None, None)?;
    write_u8(&mut state.output, READY)?;
    write_u64(&mut state.output, generation)?;
    write_u64(&mut state.output, limit)?;
    state.output.flush()?;
    let mut last_id = None;
    let mut last_pts = None;
    loop {
        let tag = read_u8(&mut r)?;
        let reply_generation = read_u64(&mut r)?;
        if reply_generation != generation {
            return Err(err("stale or invalid worker generation"));
        }
        state.reply_pictures = 0;
        match tag {
            PACKET => {
                let id = read_u64(&mut r)?;
                let pts = read_u64(&mut r)?;
                let duration = read_u64(&mut r)?;
                let invisible = read_u8(&mut r)?;
                let len = read_len(&mut r)?;
                if id > MAX_SAMPLES as u64
                    || pts > MAX_PTS_NS
                    || duration > MAX_PTS_NS
                    || invisible > 1
                    || len == 0
                    || state.seen >= MAX_SAMPLES
                    || last_id.is_some_and(|last| id <= last)
                    || last_pts.is_some_and(|last| pts < last)
                {
                    return Err(err("invalid worker packet metadata"));
                }
                let data = read_bytes(&mut r, len, MAX_PACKET)?;
                if invisible == 0
                    && (state.expected.len() >= MAX_PENDING_PICTURES
                        || state.expected.insert(id, pts).is_some())
                {
                    return Err(err("pending/duplicate visible packet budget"));
                }
                state.seen += 1;
                last_id = Some(id);
                last_pts = Some(pts);
                state.submit(
                    &mut d,
                    data,
                    Some(i64::try_from(id)?),
                    Some(i64::try_from(pts)?),
                    Some(i64::try_from(duration)?),
                )?;
                write_u8(&mut state.output, ACK)?;
                write_u64(&mut state.output, generation)?;
                write_u64(&mut state.output, id)?;
                state.output.flush()?;
            }
            DRAIN => {
                while state.receive(&mut d)? {}
                if !state.expected.is_empty() {
                    return Err(err("worker end with missing pictures"));
                }
                write_u8(&mut state.output, DONE)?;
                write_u64(&mut state.output, generation)?;
                write_len(&mut state.output, state.count)?;
                state.output.flush()?;
                return Ok(());
            }
            _ => return Err(err("invalid worker message tag")),
        }
    }
}

fn main() -> R<()> {
    let args: Vec<_> = env::args().collect();
    if args.len() != 2 || args[1] != "--worker" {
        return Err(err("worker only accepts its fixed protocol mode"));
    }
    worker()
}
