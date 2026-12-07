//! Convert images and Office files to PDF, and PDF to Word.
//!
//! * Images -> PDF is built in (lopdf + image).
//! * Word / Excel / PowerPoint -> PDF uses Microsoft Office (Windows) or
//!   LibreOffice if they are installed on the computer.
//! * PDF -> Word (automatic) uses Microsoft Word (Windows) if installed, otherwise a
//!   built-in editable-text conversion, otherwise LibreOffice (keeps the layout, which
//!   also covers scans). Each can also be chosen by hand.
//!
//! No Tauri types in here so it can be tested on its own.

use base64::Engine as _;
use image::metadata::Orientation;
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, DynamicImage, ExtendedColorType, ImageDecoder, ImageFormat, ImageReader};
use lopdf::{Dictionary, Document, Object, Stream};
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ---------- public types ----------

#[derive(Serialize)]
pub struct Engines {
    pub word: bool,
    pub excel: bool,
    pub powerpoint: bool,
    pub libreoffice: bool,
    pub os: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToPdfOpts {
    pub combine: bool,
    pub page: String, // "a4" | "letter" | "fit"
    pub margin_mm: f64,
    pub out_dir: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct ConvRes {
    pub file: String,
    pub out: Option<String>,
    pub engine: Option<String>,
    pub error: Option<String>,
}

const NO_ENGINE: &str = "Word, Excel and PowerPoint files need Microsoft Office or LibreOffice installed on this computer. LibreOffice is free: libreoffice.org";

// ---------- small helpers ----------

fn ext_of(p: &str) -> String {
    Path::new(p)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn stem_of(p: &str) -> String {
    Path::new(p)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "document".to_string())
}

fn out_folder(src: &str, out_dir: Option<&str>) -> PathBuf {
    match out_dir {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => Path::new(src)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default(),
    }
}

/// dir/name.ext, or dir/name (2).ext ... if it already exists.
fn unique_path(dir: &Path, base: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{base}.{ext}"));
    if !first.exists() {
        return first;
    }
    let mut n = 2u32;
    loop {
        let p = dir.join(format!("{base} ({n}).{ext}"));
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}

fn fail(file: &str, e: impl Into<String>) -> ConvRes {
    ConvRes { file: file.to_string(), out: None, engine: None, error: Some(e.into()) }
}

fn done(file: &str, out: &Path, engine: &str) -> ConvRes {
    ConvRes {
        file: file.to_string(),
        out: Some(out.to_string_lossy().into_owned()),
        engine: Some(engine.to_string()),
        error: None,
    }
}

/// Copy a finished temp file to its final, collision-free name.
fn deliver(src: &Path, dir: &Path, base: &str, ext: &str) -> Result<PathBuf, String> {
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir).map_err(|e| format!("Could not create the folder: {e}"))?;
    }
    let dst = unique_path(dir, base, ext);
    std::fs::copy(src, &dst).map_err(|e| format!("Could not save the file: {e}"))?;
    Ok(dst)
}

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Result<Tmp, String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("toolkit-conv-{}-{}", std::process::id(), nanos));
        std::fs::create_dir_all(&p).map_err(|e| format!("Could not create a temporary folder: {e}"))?;
        Ok(Tmp(p))
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------- running other programs ----------

#[allow(unused_mut)]
fn quiet(mut c: Command) -> Command {
    // no flashing console window on Windows
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

/// Runs a command, waits up to `secs`, returns (success, combined output).
fn run(mut c: Command, secs: u64) -> Result<(bool, String), String> {
    use std::io::Read;
    use std::sync::mpsc;
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut ch = c.spawn().map_err(|e| e.to_string())?;
    // Read both pipes on their own threads so a chatty program can never fill the
    // pipe and freeze while we wait for it to finish.
    let (tx, rx) = mpsc::channel::<(bool, Vec<u8>)>();
    if let Some(mut p) = ch.stdout.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = p.read_to_end(&mut b);
            let _ = tx.send((false, b));
        });
    }
    if let Some(mut p) = ch.stderr.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = p.read_to_end(&mut b);
            let _ = tx.send((true, b));
        });
    }
    drop(tx);
    let t0 = Instant::now();
    let status = loop {
        match ch.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if t0.elapsed() > Duration::from_secs(secs) {
                    let _ = ch.kill();
                    let _ = ch.wait();
                    return Err(format!(
                        "The conversion took longer than {secs} seconds and was stopped. The file may be password-protected or very large."
                    ));
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let (mut err, mut out) = (Vec::new(), Vec::new());
    // a helper process can keep a pipe open after the main one exits, so do not wait forever
    while let Ok((is_err, b)) = rx.recv_timeout(Duration::from_secs(2)) {
        if is_err { err = b } else { out = b }
    }
    let log = format!("{}{}", String::from_utf8_lossy(&err), String::from_utf8_lossy(&out));
    Ok((status.success(), log))
}

fn short(log: &str) -> String {
    let mut t = log.trim().to_string();
    // PowerShell wraps errors in CLIXML when its output is captured; pull the text out.
    if t.contains("CLIXML") {
        const TAG: &str = "<S S=\"Error\">";
        let mut msg = String::new();
        let mut rest = t.as_str();
        while let Some(i) = rest.find(TAG) {
            let r = &rest[i + TAG.len()..];
            let j = r.find("</S>").unwrap_or(r.len());
            msg.push_str(&r[..j]);
            rest = &r[j..];
        }
        let msg = msg
            .replace("_x000D__x000A_", " ")
            .replace("_x000A_", " ")
            .replace("_x000D_", " ")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
        if !msg.trim().is_empty() {
            t = msg.trim().to_string();
        }
    }
    if t.is_empty() {
        "The program did not produce a file.".to_string()
    } else {
        t.chars().take(300).collect()
    }
}

// ---------- engine detection ----------

struct Found {
    word: bool,
    excel: bool,
    ppt: bool,
    lo: Option<PathBuf>,
}

fn com_installed(prog: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let mut c = quiet(Command::new("reg"));
    c.args(["query", &format!("HKCR\\{prog}\\CLSID")])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c.status().map(|s| s.success()).unwrap_or(false)
}

fn on_path(names: &[&str]) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        for n in names {
            let mut cand = dir.join(n);
            if cfg!(windows) {
                cand.set_extension("exe");
            }
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn find_lo() -> Option<PathBuf> {
    let mut c: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for env in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Ok(p) = std::env::var(env) {
                c.push(Path::new(&p).join("LibreOffice").join("program").join("soffice.exe"));
            }
        }
    }
    if cfg!(target_os = "macos") {
        c.push(PathBuf::from("/Applications/LibreOffice.app/Contents/MacOS/soffice"));
    }
    if let Some(p) = on_path(&["soffice", "libreoffice"]) {
        c.push(p);
    }
    c.into_iter().find(|p| p.is_file())
}

fn detect() -> Found {
    Found {
        word: com_installed("Word.Application"),
        excel: com_installed("Excel.Application"),
        ppt: com_installed("PowerPoint.Application"),
        lo: find_lo(),
    }
}

pub fn engines() -> Engines {
    let f = detect();
    Engines {
        word: f.word,
        excel: f.excel,
        powerpoint: f.ppt,
        libreoffice: f.lo.is_some(),
        os: std::env::consts::OS.to_string(),
    }
}

// ---------- Microsoft Office (Windows, through PowerShell COM) ----------

// The paths arrive in the TK_IN / TK_OUT environment variables, so odd characters
// in file names can never break the script. Each script only quits Office when it
// started that copy itself, so it never closes something the user has open.

const PS_WORD_PDF: &str = r#"
$ErrorActionPreference='Stop'
$app=$null;$before=-1
try{
 $app=New-Object -ComObject Word.Application
 $app.Visible=$false;$app.DisplayAlerts=0
 $before=$app.Documents.Count
 $doc=$app.Documents.Open($env:TK_IN,$false,$true,$false,'x')
 $doc.ExportAsFixedFormat($env:TK_OUT,17)
 $doc.Close($false)
}finally{ if($app -and $before -le 0){ $app.Quit() } }
"#;

const PS_EXCEL_PDF: &str = r#"
$ErrorActionPreference='Stop'
$app=$null;$before=-1
try{
 $app=New-Object -ComObject Excel.Application
 $app.Visible=$false;$app.DisplayAlerts=$false
 $before=$app.Workbooks.Count
 $wb=$app.Workbooks.Open($env:TK_IN,0,$true,[Type]::Missing,'x')
 $wb.ExportAsFixedFormat(0,$env:TK_OUT)
 $wb.Close($false)
}finally{ if($app -and $before -le 0){ $app.Quit() } }
"#;

const PS_PPT_PDF: &str = r#"
$ErrorActionPreference='Stop'
$app=$null;$before=-1
try{
 $app=New-Object -ComObject PowerPoint.Application
 $before=$app.Presentations.Count
 $pres=$app.Presentations.Open($env:TK_IN,-1,0,0)
 $pres.SaveAs($env:TK_OUT,32)
 $pres.Close()
}finally{ if($app -and $before -le 0){ $app.Quit() } }
"#;

const PS_WORD_DOCX: &str = r#"
$ErrorActionPreference='Stop'
$app=$null;$before=-1
try{
 $app=New-Object -ComObject Word.Application
 $app.Visible=$false;$app.DisplayAlerts=0
 $before=$app.Documents.Count
 $doc=$app.Documents.Open($env:TK_IN,$false,$false,$false,'x')
 $o=$env:TK_OUT
 $doc.SaveAs([ref]$o,[ref]16)
 $doc.Close($false)
}finally{ if($app -and $before -le 0){ $app.Quit() } }
"#;

/// Process ids of a running Office program (Windows only).
fn office_pids(exe: &str) -> Vec<u32> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut c = quiet(Command::new("tasklist"));
    c.args(["/FI", &format!("IMAGENAME eq {exe}"), "/FO", "CSV", "/NH"]);
    match run(c, 15) {
        Ok((_, log)) => log
            .lines()
            .filter_map(|l| l.split("\",\"").nth(1).and_then(|p| p.trim_matches('"').parse().ok()))
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn com_convert(script: &str, input: &Path, output: &Path) -> Result<(), String> {
    let exe = if script.contains("Word.Application") {
        "WINWORD.EXE"
    } else if script.contains("Excel.Application") {
        "EXCEL.EXE"
    } else {
        "POWERPNT.EXE"
    };
    let before = office_pids(exe);
    let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let enc = base64::engine::general_purpose::STANDARD.encode(utf16);
    let mut c = quiet(Command::new("powershell"));
    c.args([
        "-NoProfile",
        "-NonInteractive",
        "-Sta",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &enc,
    ])
    .env("TK_IN", input)
    .env("TK_OUT", output);
    let (ok, log) = match run(c, 120) {
        Ok(v) => v,
        Err(e) => {
            // Stopping PowerShell does not close Office. Close only the copy we started,
            // so a stuck hidden Word cannot block the next attempt.
            for pid in office_pids(exe) {
                if !before.contains(&pid) {
                    let mut k = quiet(Command::new("taskkill"));
                    k.args(["/F", "/PID", &pid.to_string()]);
                    let _ = run(k, 15);
                }
            }
            return Err(format!("{e} Try the LibreOffice method instead."));
        }
    };
    if ok && output.is_file() {
        Ok(())
    } else {
        Err(short(&log))
    }
}

// ---------- LibreOffice ----------

fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let enc: String = s
        .chars()
        .map(|c| match c {
            ' ' => "%20".to_string(),
            '#' => "%23".to_string(),
            '%' => "%25".to_string(),
            _ => c.to_string(),
        })
        .collect();
    if enc.starts_with('/') {
        format!("file://{enc}")
    } else {
        format!("file:///{enc}")
    }
}

/// `to` is e.g. "pdf" or "docx:MS Word 2007 XML". Returns the file LibreOffice wrote.
fn lo_convert(lo: &Path, input: &Path, work: &Path, to: &str, infilter: Option<&str>) -> Result<PathBuf, String> {
    let outdir = work.join("lo-out");
    std::fs::create_dir_all(&outdir).map_err(|e| e.to_string())?;
    let mut c = quiet(Command::new(lo));
    c.arg(format!("-env:UserInstallation={}", file_url(&work.join("lo-profile"))))
        .args(["--headless", "--norestore", "--nolockcheck"]);
    if let Some(f) = infilter {
        c.arg(format!("--infilter={f}"));
    }
    c.arg("--convert-to").arg(to).arg("--outdir").arg(&outdir).arg(input);
    let (ok, log) = run(c, 180)?;
    let ext = to.split(':').next().unwrap_or("pdf");
    let produced = outdir.join(format!("{}.{}", stem_of(&input.to_string_lossy()), ext));
    if ok && produced.is_file() {
        Ok(produced)
    } else {
        Err(short(&log))
    }
}

// ---------- images -> PDF ----------

struct Prepared {
    w: u32,
    h: u32,
    gray: bool,
    jpeg: bool,
    data: Vec<u8>,
}

/// Reads (width, height, components) of a baseline/progressive JPEG with 8-bit samples.
fn jpeg_info(b: &[u8]) -> Option<(u32, u32, u8)> {
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 4 <= b.len() {
        if b[i] != 0xFF {
            i += 1;
            continue;
        }
        let m = b[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        if m == 0x00 || m == 0x01 || (0xD0..=0xD8).contains(&m) {
            i += 2;
            continue;
        }
        let len = ((b[i + 2] as usize) << 8) | b[i + 3] as usize;
        let sof = matches!(m, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
        if sof {
            if i + 10 > b.len() || b[i + 4] != 8 {
                return None;
            }
            let h = ((b[i + 5] as u32) << 8) | b[i + 6] as u32;
            let w = ((b[i + 7] as u32) << 8) | b[i + 8] as u32;
            return Some((w, h, b[i + 9]));
        }
        if m == 0xDA {
            return None; // reached the scan without a frame header
        }
        i += 2 + len;
    }
    None
}

/// A plain JPEG can go into the PDF untouched (no quality loss, no size growth).
fn try_raw_jpeg(path: &str) -> Option<Prepared> {
    let bytes = std::fs::read(path).ok()?;
    let (w, h, comps) = jpeg_info(&bytes)?;
    if (comps != 1 && comps != 3) || w == 0 || h == 0 {
        return None;
    }
    let upright = {
        let mut dec = ImageReader::with_format(Cursor::new(&bytes[..]), ImageFormat::Jpeg)
            .into_decoder()
            .ok()?;
        dec.orientation().unwrap_or(Orientation::NoTransforms) == Orientation::NoTransforms
    };
    if !upright {
        return None; // photo is stored rotated; decode and turn it upright instead
    }
    Some(Prepared { w, h, gray: comps == 1, jpeg: true, data: bytes })
}

fn flate(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(raw).map_err(|e| e.to_string())?;
    e.finish().map_err(|e| e.to_string())
}

fn prepare(path: &str) -> Result<Prepared, String> {
    let name = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if matches!(ext_of(path).as_str(), "jpg" | "jpeg") {
        if let Some(p) = try_raw_jpeg(path) {
            return Ok(p);
        }
    }
    let bad = |e: String| format!("{name}: {e}");
    let mut dec = ImageReader::open(path)
        .map_err(|e| bad(e.to_string()))?
        .with_guessed_format()
        .map_err(|e| bad(e.to_string()))?
        .into_decoder()
        .map_err(|e| bad(e.to_string()))?;
    let o = dec.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec).map_err(|e| bad(e.to_string()))?;
    img.apply_orientation(o);
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err(bad("the image is empty".into()));
    }
    let gray = matches!(
        img.color(),
        ColorType::L8 | ColorType::L16 | ColorType::La8 | ColorType::La16
    );
    let alpha = img.color().has_alpha();
    // A JPEG that had to be turned upright (or is CMYK) stays a JPEG, so the PDF stays small.
    if matches!(ext_of(path).as_str(), "jpg" | "jpeg") && !alpha {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut enc = JpegEncoder::new_with_quality(&mut buf, 92);
            let r = if gray {
                enc.encode(img.to_luma8().as_raw(), w, h, ExtendedColorType::L8)
            } else {
                enc.encode(img.to_rgb8().as_raw(), w, h, ExtendedColorType::Rgb8)
            };
            r.map_err(|e| bad(e.to_string()))?;
        }
        return Ok(Prepared { w, h, gray, jpeg: true, data: buf });
    }
    let raw: Vec<u8> = if gray {
        if alpha {
            // flatten onto white
            img.to_luma_alpha8()
                .pixels()
                .map(|p| ((p[0] as u32 * p[1] as u32 + 255 * (255 - p[1] as u32)) / 255) as u8)
                .collect()
        } else {
            img.to_luma8().into_raw()
        }
    } else if alpha {
        let mut v = Vec::with_capacity((w * h * 3) as usize);
        for p in img.to_rgba8().pixels() {
            let a = p[3] as u32;
            for k in 0..3 {
                v.push(((p[k] as u32 * a + 255 * (255 - a)) / 255) as u8);
            }
        }
        v
    } else {
        img.to_rgb8().into_raw()
    };
    Ok(Prepared { w, h, gray, jpeg: false, data: flate(&raw)? })
}

fn name_obj(s: &str) -> Object {
    Object::Name(s.as_bytes().to_vec())
}

/// One PDF page per image. page = "a4" | "letter" | "fit".
fn build_pdf(items: Vec<Prepared>, page: &str, margin_mm: f64) -> Document {
    let m = (margin_mm.max(0.0) * 72.0 / 25.4).min(200.0);
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut kids: Vec<Object> = Vec::new();

    for it in items {
        let (w, h) = (it.w as f64, it.h as f64);
        let (pw, ph, x, y, dw, dh) = if page == "fit" {
            // treat the image as 96 dpi, but never beyond the PDF page limit
            let k = (0.75f64).min(14000.0 / w.max(h));
            let (iw, ih) = (w * k, h * k);
            (iw + 2.0 * m, ih + 2.0 * m, m, m, iw, ih)
        } else {
            let (mut pw, mut ph) = if page == "letter" { (612.0, 792.0) } else { (595.0, 842.0) };
            if w > h {
                std::mem::swap(&mut pw, &mut ph);
            }
            let aw = (pw - 2.0 * m).max(20.0);
            let ah = (ph - 2.0 * m).max(20.0);
            let s = (aw / w).min(ah / h);
            let (dw, dh) = (w * s, h * s);
            (pw, ph, (pw - dw) / 2.0, (ph - dh) / 2.0, dw, dh)
        };

        let mut d = Dictionary::new();
        d.set("Type", name_obj("XObject"));
        d.set("Subtype", name_obj("Image"));
        d.set("Width", Object::Integer(it.w as i64));
        d.set("Height", Object::Integer(it.h as i64));
        d.set("ColorSpace", name_obj(if it.gray { "DeviceGray" } else { "DeviceRGB" }));
        d.set("BitsPerComponent", Object::Integer(8));
        d.set("Filter", name_obj(if it.jpeg { "DCTDecode" } else { "FlateDecode" }));
        let img_id = doc.add_object(Object::Stream(Stream::new(d, it.data)));

        let content = format!("q {dw:.2} 0 0 {dh:.2} {x:.2} {y:.2} cm /Im0 Do Q");
        let cid = doc.add_object(Object::Stream(Stream::new(Dictionary::new(), content.into_bytes())));

        let mut xo = Dictionary::new();
        xo.set("Im0", Object::Reference(img_id));
        let mut res = Dictionary::new();
        res.set("XObject", Object::Dictionary(xo));

        let mut pg = Dictionary::new();
        pg.set("Type", name_obj("Page"));
        pg.set("Parent", Object::Reference(pages_id));
        pg.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(pw.round() as i64),
                Object::Integer(ph.round() as i64),
            ]),
        );
        pg.set("Resources", Object::Dictionary(res));
        pg.set("Contents", Object::Reference(cid));
        let pid = doc.add_object(Object::Dictionary(pg));
        kids.push(Object::Reference(pid));
    }

    let mut pd = Dictionary::new();
    pd.set("Type", name_obj("Pages"));
    pd.set("Count", Object::Integer(kids.len() as i64));
    pd.set("Kids", Object::Array(kids));
    doc.objects.insert(pages_id, Object::Dictionary(pd));

    let mut cd = Dictionary::new();
    cd.set("Type", name_obj("Catalog"));
    cd.set("Pages", Object::Reference(pages_id));
    let cat = doc.add_object(Object::Dictionary(cd));
    doc.trailer.set("Root", Object::Reference(cat));
    doc.compress();
    doc
}

fn save_pdf(mut doc: Document, tmp: &Path) -> Result<PathBuf, String> {
    let p = unique_path(tmp, "img", "pdf");
    doc.save(&p).map_err(|e| format!("Could not build the PDF: {e}"))?;
    Ok(p)
}

// ---------- any file -> PDF ----------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Image,
    Word,
    Excel,
    Ppt,
}

fn kind_of(p: &str) -> Option<Kind> {
    match ext_of(p).as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "tif" | "tiff" | "bmp" | "gif" => Some(Kind::Image),
        "doc" | "docx" | "docm" | "rtf" | "odt" => Some(Kind::Word),
        "xls" | "xlsx" | "xlsm" | "ods" | "csv" => Some(Kind::Excel),
        "ppt" | "pptx" | "pps" | "ppsx" | "odp" => Some(Kind::Ppt),
        _ => None,
    }
}

fn office_to_pdf(path: &str, kind: Kind, f: &Found, work: &Path) -> Result<(PathBuf, String), String> {
    let (have, script, name) = match kind {
        Kind::Word => (f.word, PS_WORD_PDF, "Microsoft Word"),
        Kind::Excel => (f.excel, PS_EXCEL_PDF, "Microsoft Excel"),
        _ => (f.ppt, PS_PPT_PDF, "Microsoft PowerPoint"),
    };
    let mut office_err: Option<String> = None;
    if cfg!(windows) && have {
        let out = work.join("office.pdf");
        match com_convert(script, Path::new(path), &out) {
            Ok(()) => return Ok((out, name.to_string())),
            Err(e) => office_err = Some(format!("{name} could not convert this file: {e}")),
        }
    }
    if let Some(lo) = &f.lo {
        return lo_convert(lo, Path::new(path), work, "pdf", None)
            .map(|p| (p, "LibreOffice".to_string()))
            .map_err(|e| office_err.unwrap_or(format!("LibreOffice could not convert this file: {e}")));
    }
    Err(office_err.unwrap_or_else(|| NO_ENGINE.to_string()))
}

pub fn to_pdf(files: &[String], o: &ToPdfOpts, progress: &dyn Fn(usize, usize)) -> Vec<ConvRes> {
    let n = files.len();
    let mut res: Vec<ConvRes> = Vec::new();
    let tmp = match Tmp::new() {
        Ok(t) => t,
        Err(e) => return files.iter().map(|f| fail(f, e.clone())).collect(),
    };
    let found = detect();
    let out_dir = o.out_dir.as_deref();
    let mut step = 0usize;

    // images
    let imgs: Vec<&String> = files.iter().filter(|f| kind_of(f) == Some(Kind::Image)).collect();
    if o.combine && !imgs.is_empty() {
        let mut ok_files: Vec<&String> = Vec::new();
        let mut items: Vec<Prepared> = Vec::new();
        for f in &imgs {
            match prepare(f) {
                Ok(p) => {
                    items.push(p);
                    ok_files.push(f);
                }
                Err(e) => res.push(fail(f, e)),
            }
            step += 1;
            progress(step, n);
        }
        if !items.is_empty() {
            let built = save_pdf(build_pdf(items, &o.page, o.margin_mm), &tmp.0).and_then(|p| {
                deliver(
                    &p,
                    &out_folder(ok_files[0], out_dir),
                    &format!("{}_combined", stem_of(ok_files[0])),
                    "pdf",
                )
            });
            for f in &ok_files {
                match &built {
                    Ok(p) => res.push(done(f, p, "Built in")),
                    Err(e) => res.push(fail(f, e.clone())),
                }
            }
        }
    } else {
        for f in &imgs {
            let r = prepare(f)
                .and_then(|p| save_pdf(build_pdf(vec![p], &o.page, o.margin_mm), &tmp.0))
                .and_then(|p| deliver(&p, &out_folder(f, out_dir), &stem_of(f), "pdf"));
            res.push(match r {
                Ok(p) => done(f, &p, "Built in"),
                Err(e) => fail(f, e),
            });
            step += 1;
            progress(step, n);
        }
    }

    // Word / Excel / PowerPoint, and anything we do not know
    for (i, f) in files.iter().enumerate() {
        match kind_of(f) {
            Some(Kind::Image) => continue,
            Some(k) => {
                let work = tmp.0.join(format!("o{i}"));
                let r = std::fs::create_dir_all(&work)
                    .map_err(|e| e.to_string())
                    .and_then(|_| office_to_pdf(f, k, &found, &work))
                    .and_then(|(p, eng)| {
                        deliver(&p, &out_folder(f, out_dir), &stem_of(f), "pdf").map(|d| (d, eng))
                    });
                res.push(match r {
                    Ok((p, eng)) => done(f, &p, &eng),
                    Err(e) => fail(f, e),
                });
            }
            None => res.push(fail(f, "This file type is not supported.")),
        }
        step += 1;
        progress(step, n);
    }
    res
}

// ---------- PDF -> Word ----------

fn xml_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            c if (c as u32) < 0x20 && c != '\t' => {}
            c => o.push(c),
        }
    }
    o
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = flate2::Crc::new();
    c.update(data);
    c.sum()
}

/// Smallest possible zip writer: every entry is stored, not compressed.
fn zip_store(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in entries {
        let off = out.len() as u32;
        let crc = crc32(data);
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0x0021u16.to_le_bytes()); // date 1980-01-01
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // made by
        central.extend_from_slice(&20u16.to_le_bytes()); // needed
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x0021u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&off.to_le_bytes());
        central.extend_from_slice(nb);
    }
    let cd_off = out.len() as u32;
    let cd_len = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Text-only fallback: the text of each PDF page becomes paragraphs in a .docx.
fn basic_docx(path: &str) -> Result<Vec<u8>, String> {
    let doc = Document::load(path).map_err(|e| e.to_string())?;
    if doc.trailer.has(b"Encrypt") {
        return Err("This PDF is password-protected. Remove the password first.".into());
    }
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    let mut body = String::new();
    let mut any = false;
    let mut garbled = false;
    let mut failed_pages = 0usize;
    for (i, pn) in pages.iter().enumerate() {
        let text = match doc.extract_text(&[*pn]) {
            Ok(t) => t,
            Err(_) => {
                failed_pages += 1;
                String::new()
            }
        };
        for line in text.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            // lopdf writes this marker instead of text for fonts it cannot decode
            if t.contains("Unimplemented?") {
                garbled = true;
                continue;
            }
            any = true;
            body.push_str(&format!(
                "<w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
                xml_escape(t)
            ));
        }
        if i + 1 < pages.len() {
            body.push_str("<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>");
        }
    }
    if garbled || (!any && failed_pages > 0) {
        return Err("The text in this PDF uses fonts the built-in converter cannot read. Choose LibreOffice or Microsoft Word as the method instead.".into());
    }
    if !any {
        return Err("No selectable text was found in this PDF. It is probably a scan, and text recognition (OCR) is not included. Install Microsoft Word or LibreOffice to get a better result.".into());
    }
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}\
<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/><w:pgMar w:top=\"1134\" w:right=\"1134\" w:bottom=\"1134\" w:left=\"1134\" w:header=\"708\" w:footer=\"708\" w:gutter=\"0\"/></w:sectPr></w:body></w:document>"
    );
    let content_types = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/></Types>";
    let rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>";
    Ok(zip_store(&[
        ("[Content_Types].xml", content_types.as_bytes().to_vec()),
        ("_rels/.rels", rels.as_bytes().to_vec()),
        ("word/document.xml", document.into_bytes()),
    ]))
}

fn pdf_to_word_one(path: &str, method: &str, f: &Found, work: &Path) -> Result<(PathBuf, String), String> {
    let order: Vec<&str> = match method {
        "word" => vec!["word"],
        "libreoffice" => vec!["lo"],
        "basic" => vec!["basic"],
        _ => vec!["word", "basic", "lo"],
    };
    let explicit = order.len() == 1;
    let mut last = String::new();
    for m in order {
        match m {
            "word" => {
                if !(cfg!(windows) && f.word) {
                    if explicit {
                        return Err("Microsoft Word is not installed on this computer.".into());
                    }
                    continue;
                }
                let out = work.join("word.docx");
                match com_convert(PS_WORD_DOCX, Path::new(path), &out) {
                    Ok(()) => return Ok((out, "Microsoft Word".into())),
                    Err(e) => last = format!("Microsoft Word could not convert this file: {e}"),
                }
            }
            "lo" => {
                let Some(lo) = &f.lo else {
                    if explicit {
                        return Err("LibreOffice is not installed on this computer.".into());
                    }
                    continue;
                };
                match lo_convert(lo, Path::new(path), work, "docx:MS Word 2007 XML", Some("writer_pdf_import")) {
                    Ok(p) => return Ok((p, "LibreOffice".into())),
                    Err(e) => last = format!("LibreOffice could not convert this file: {e}"),
                }
            }
            _ => match basic_docx(path) {
                Ok(bytes) => {
                    let out = work.join("basic.docx");
                    std::fs::write(&out, bytes).map_err(|e| e.to_string())?;
                    return Ok((out, "Built in (text only)".into()));
                }
                Err(e) => last = e,
            },
        }
    }
    Err(if last.is_empty() { "No conversion method is available.".to_string() } else { last })
}

pub fn pdf_to_word(
    files: &[String],
    method: &str,
    out_dir: Option<&str>,
    progress: &dyn Fn(usize, usize),
) -> Vec<ConvRes> {
    let n = files.len();
    let tmp = match Tmp::new() {
        Ok(t) => t,
        Err(e) => return files.iter().map(|f| fail(f, e.clone())).collect(),
    };
    let found = detect();
    let mut res = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let work = tmp.0.join(format!("w{i}"));
        let r = std::fs::create_dir_all(&work)
            .map_err(|e| e.to_string())
            .and_then(|_| pdf_to_word_one(f, method, &found, &work))
            .and_then(|(p, eng)| {
                deliver(&p, &out_folder(f, out_dir), &stem_of(f), "docx").map(|d| (d, eng))
            });
        res.push(match r {
            Ok((p, eng)) => done(f, &p, &eng),
            Err(e) => fail(f, e),
        });
        progress(i + 1, n);
    }
    res
}