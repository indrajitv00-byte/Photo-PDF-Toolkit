//! Convert images and Office files to PDF, and PDF to Word.
//!
//! * Images -> PDF is built in (lopdf + image).
//! * Word / Excel / PowerPoint -> PDF uses Microsoft Office (Windows) or
//!   LibreOffice if they are installed on the computer.
//! * PDF -> Word uses Microsoft Word when available, otherwise a built-in converter or
//!   LibreOffice.
//!
//! No Tauri types in here so it can be tested on its own.

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{ColorType, DynamicImage, ExtendedColorType, ImageDecoder, ImageFormat, ImageReader};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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
    ConvRes {
        file: file.to_string(),
        out: None,
        engine: None,
        error: Some(e.into()),
    }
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
        std::fs::create_dir_all(&p)
            .map_err(|e| format!("Could not create a temporary folder: {e}"))?;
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
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
        if is_err {
            err = b
        } else {
            out = b
        }
    }
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&err),
        String::from_utf8_lossy(&out)
    );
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
                c.push(
                    Path::new(&p)
                        .join("LibreOffice")
                        .join("program")
                        .join("soffice.exe"),
                );
            }
        }
    }
    if cfg!(target_os = "macos") {
        c.push(PathBuf::from(
            "/Applications/LibreOffice.app/Contents/MacOS/soffice",
        ));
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
 $app.Visible=$true;$app.DisplayAlerts=0
 $before=$app.Documents.Count
 $app.Activate()
 $app.Options.ConfirmConversions=$false
 $app.Options.UpdateLinksAtOpen=$false
 $doc=$app.Documents.OpenNoRepairDialog($env:TK_IN,$false,$true,$false,'')
 $doc.SaveAs2($env:TK_OUT,16)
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
            .filter_map(|l| {
                l.split("\",\"")
                    .nth(1)
                    .and_then(|p| p.trim_matches('"').parse().ok())
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn com_convert(
    script: &str,
    input: &Path,
    output: &Path,
    timeout_base_secs: u64,
) -> Result<(), String> {
    let exe = if script.contains("Word.Application") {
        "WINWORD.EXE"
    } else if script.contains("Excel.Application") {
        "EXCEL.EXE"
    } else {
        "POWERPNT.EXE"
    };
    let before = office_pids(exe);
    let utf16: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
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
    let mb = std::fs::metadata(input)
        .map(|m| m.len() as f64 / 1_048_576.0)
        .unwrap_or(0.0);
    let secs = (timeout_base_secs as f64 + mb * 25.0).min(900.0) as u64;
    let (ok, log) = match run(c, secs) {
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
            return Err(if exe == "WINWORD.EXE" {
                format!("{e} Word may be waiting for confirmation; retry and accept any prompt in its window.")
            } else {
                format!("{e} Try the LibreOffice method instead.")
            });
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
fn lo_convert(
    lo: &Path,
    input: &Path,
    work: &Path,
    to: &str,
    infilter: Option<&str>,
) -> Result<PathBuf, String> {
    let outdir = work.join("lo-out");
    std::fs::create_dir_all(&outdir).map_err(|e| e.to_string())?;
    let mut c = quiet(Command::new(lo));
    c.arg(format!(
        "-env:UserInstallation={}",
        file_url(&work.join("lo-profile"))
    ))
    .args(["--headless", "--norestore", "--nolockcheck"]);
    if let Some(f) = infilter {
        c.arg(format!("--infilter={f}"));
    }
    c.arg("--convert-to")
        .arg(to)
        .arg("--outdir")
        .arg(&outdir)
        .arg(input);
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
    Some(Prepared {
        w,
        h,
        gray: comps == 1,
        jpeg: true,
        data: bytes,
    })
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
        return Ok(Prepared {
            w,
            h,
            gray,
            jpeg: true,
            data: buf,
        });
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
    Ok(Prepared {
        w,
        h,
        gray,
        jpeg: false,
        data: flate(&raw)?,
    })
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
            let (mut pw, mut ph) = if page == "letter" {
                (612.0, 792.0)
            } else {
                (595.0, 842.0)
            };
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
        d.set(
            "ColorSpace",
            name_obj(if it.gray { "DeviceGray" } else { "DeviceRGB" }),
        );
        d.set("BitsPerComponent", Object::Integer(8));
        d.set(
            "Filter",
            name_obj(if it.jpeg { "DCTDecode" } else { "FlateDecode" }),
        );
        let img_id = doc.add_object(Object::Stream(Stream::new(d, it.data)));

        let content = format!("q {dw:.2} 0 0 {dh:.2} {x:.2} {y:.2} cm /Im0 Do Q");
        let cid = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            content.into_bytes(),
        )));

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
    doc.save(&p)
        .map_err(|e| format!("Could not build the PDF: {e}"))?;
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

fn office_to_pdf(
    path: &str,
    kind: Kind,
    f: &Found,
    work: &Path,
) -> Result<(PathBuf, String), String> {
    let (have, script, name) = match kind {
        Kind::Word => (f.word, PS_WORD_PDF, "Microsoft Word"),
        Kind::Excel => (f.excel, PS_EXCEL_PDF, "Microsoft Excel"),
        _ => (f.ppt, PS_PPT_PDF, "Microsoft PowerPoint"),
    };
    let mut office_err: Option<String> = None;
    if cfg!(windows) && have {
        let out = work.join("office.pdf");
        match com_convert(script, Path::new(path), &out, 120) {
            Ok(()) => return Ok((out, name.to_string())),
            Err(e) => office_err = Some(format!("{name} could not convert this file: {e}")),
        }
    }
    if let Some(lo) = &f.lo {
        return lo_convert(lo, Path::new(path), work, "pdf", None)
            .map(|p| (p, "LibreOffice".to_string()))
            .map_err(|e| {
                office_err.unwrap_or(format!("LibreOffice could not convert this file: {e}"))
            });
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
    let imgs: Vec<&String> = files
        .iter()
        .filter(|f| kind_of(f) == Some(Kind::Image))
        .collect();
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
            '\u{FFFE}' | '\u{FFFF}' => {}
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

const WORD_MAX_PAGE_PT: f64 = 1570.0;

fn inherited_page_rect(doc: &Document, mut pid: ObjectId, key: &[u8]) -> Option<[f64; 4]> {
    for _ in 0..32 {
        let d = doc.get_dictionary(pid).ok()?;
        if let Ok(o) = d.get(key) {
            let a = res(doc, o).as_array().ok()?;
            if a.len() < 4 {
                return None;
            }
            let v: Vec<f64> = a
                .iter()
                .take(4)
                .map(|o| num(res(doc, o)))
                .collect::<Option<_>>()?;
            return Some([
                v[0].min(v[2]),
                v[1].min(v[3]),
                v[0].max(v[2]),
                v[1].max(v[3]),
            ]);
        }
        match d.get(b"Parent").ok() {
            Some(Object::Reference(parent)) => pid = *parent,
            _ => return None,
        }
    }
    None
}

fn scale_oversized_pages_for_word(doc: &mut Document) -> Result<usize, String> {
    let pages: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    let mut scaled = 0;
    for pid in pages {
        let (x0, y0, x1, y1) = page_box(doc, pid);
        let (w, h) = (x1 - x0, y1 - y0);
        if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
            continue;
        }
        let unit = doc
            .get_dictionary(pid)
            .ok()
            .and_then(|d| d.get(b"UserUnit").ok())
            .map(|o| num(res(doc, o)).unwrap_or(1.0))
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0);
        let s = (WORD_MAX_PAGE_PT / (w * unit))
            .min(WORD_MAX_PAGE_PT / (h * unit))
            .min(1.0);
        if s >= 1.0 {
            continue;
        }
        let matrix_scale = s * unit;
        let new_w = w * matrix_scale;
        let new_h = h * matrix_scale;
        let mut content = doc
            .get_page_content(pid)
            .map_err(|e| format!("Could not prepare an oversized PDF page for Word: {e}"))?;
        let mut wrapped = format!(
            "q\n{matrix_scale:.8} 0 0 {matrix_scale:.8} {:.8} {:.8} cm\n",
            -x0 * matrix_scale,
            -y0 * matrix_scale
        )
        .into_bytes();
        wrapped.append(&mut content);
        wrapped.extend_from_slice(b"\nQ\n");

        let crop = inherited_page_rect(doc, pid, b"CropBox");
        let art = inherited_page_rect(doc, pid, b"ArtBox");
        let bleed = inherited_page_rect(doc, pid, b"BleedBox");
        let trim = inherited_page_rect(doc, pid, b"TrimBox");
        let contents_id = doc.add_object(Stream::new(Dictionary::new(), wrapped));
        let d = doc
            .get_dictionary_mut(pid)
            .map_err(|e| format!("Could not update an oversized PDF page: {e}"))?;
        d.set("Contents", Object::Reference(contents_id));
        d.set(
            "MediaBox",
            vec![
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(new_w as f32),
                Object::Real(new_h as f32),
            ],
        );
        d.set("UserUnit", Object::Real(1.0));
        for (key, rect) in [
            (b"CropBox".as_slice(), crop),
            (b"ArtBox".as_slice(), art),
            (b"BleedBox".as_slice(), bleed),
            (b"TrimBox".as_slice(), trim),
        ] {
            if let Some([rx0, ry0, rx1, ry1]) = rect {
                let map = |v: f64, origin: f64, factor: f64| (v - origin) * factor;
                let a = map(rx0, x0, matrix_scale).clamp(0.0, new_w);
                let b = map(ry0, y0, matrix_scale).clamp(0.0, new_h);
                let c = map(rx1, x0, matrix_scale).clamp(0.0, new_w);
                let e = map(ry1, y0, matrix_scale).clamp(0.0, new_h);
                d.set(
                    key,
                    vec![
                        Object::Real(a as f32),
                        Object::Real(b as f32),
                        Object::Real(c as f32),
                        Object::Real(e as f32),
                    ],
                );
            }
        }
        scaled += 1;
    }
    Ok(scaled)
}

fn word_compatible_input(path: &str, work: &Path) -> Result<(PathBuf, usize), String> {
    let mut doc = Document::load(path)
        .map_err(|e| format!("Could not inspect the PDF page sizes for Word: {e}"))?;
    if doc.trailer.has(b"Encrypt") {
        return Ok((PathBuf::from(path), 0));
    }
    let scaled = scale_oversized_pages_for_word(&mut doc)?;
    if scaled == 0 {
        return Ok((PathBuf::from(path), 0));
    }
    let out = work.join("word-compatible.pdf");
    doc.save(&out)
        .map_err(|e| format!("Could not prepare the PDF for Word: {e}"))?;
    Ok((out, scaled))
}

// ---------- layout-aware PDF -> docx (built in) ----------
//
// Reads the positioned text of every page, rebuilds lines and paragraphs, and writes
// real Word paragraphs (headings keep their size, centred text stays centred, columns
// become tab stops). No page breaks are added, so there are no empty pages.

enum Tok {
    Num(f64),
    Name(Vec<u8>),
    Str(Vec<u8>),
    Arr(Vec<Tok>),
    Op(Vec<u8>),
}

fn is_ws(c: u8) -> bool {
    matches!(c, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delim(c: u8) -> bool {
    is_ws(c)
        || matches!(
            c,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

fn is(w: &[u8], s: &str) -> bool {
    w == s.as_bytes()
}

fn parse_num(w: &[u8]) -> Option<f64> {
    let c = *w.first()?;
    if !(c.is_ascii_digit() || c == b'+' || c == b'-' || c == b'.') {
        return None;
    }
    std::str::from_utf8(w).ok()?.parse::<f64>().ok()
}

fn lit_string(b: &[u8], i: &mut usize) -> Vec<u8> {
    *i += 1;
    let mut depth = 1;
    let mut o: Vec<u8> = Vec::new();
    while *i < b.len() {
        let c = b[*i];
        *i += 1;
        match c {
            b'\\' => {
                if *i >= b.len() {
                    break;
                }
                let d = b[*i];
                *i += 1;
                match d {
                    b'n' => o.push(10),
                    b'r' => o.push(13),
                    b't' => o.push(9),
                    b'b' => o.push(8),
                    b'f' => o.push(12),
                    b'0'..=b'7' => {
                        let mut v = (d - b'0') as u32;
                        let mut k = 0;
                        while k < 2 && *i < b.len() && (b'0'..=b'7').contains(&b[*i]) {
                            v = v * 8 + (b[*i] - b'0') as u32;
                            *i += 1;
                            k += 1;
                        }
                        o.push((v & 0xFF) as u8);
                    }
                    10 => {}
                    13 => {
                        if *i < b.len() && b[*i] == 10 {
                            *i += 1;
                        }
                    }
                    _ => o.push(d),
                }
            }
            b'(' => {
                depth += 1;
                o.push(c);
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                o.push(c);
            }
            _ => o.push(c),
        }
    }
    o
}

fn hex_string(b: &[u8], i: &mut usize) -> Vec<u8> {
    *i += 1;
    let mut nib: Vec<u8> = Vec::new();
    while *i < b.len() {
        let c = b[*i];
        *i += 1;
        if c == b'>' {
            break;
        }
        if let Some(v) = (c as char).to_digit(16) {
            nib.push(v as u8);
        }
    }
    if nib.len() % 2 == 1 {
        nib.push(0);
    }
    nib.chunks(2).map(|p| p[0] * 16 + p[1]).collect()
}

fn skip_dict(b: &[u8], i: &mut usize) {
    let mut d: i32 = 0;
    while *i < b.len() {
        if b[*i] == b'<' && b.get(*i + 1) == Some(&b'<') {
            d += 1;
            *i += 2;
        } else if b[*i] == b'>' && b.get(*i + 1) == Some(&b'>') {
            d -= 1;
            *i += 2;
            if d <= 0 {
                break;
            }
        } else {
            *i += 1;
        }
    }
}

fn skip_inline_image(b: &[u8], i: &mut usize) {
    let mut j = *i;
    while j + 2 < b.len() {
        if &b[j..j + 2] == b"ID" && j > 0 && is_ws(b[j - 1]) && is_ws(b[j + 2]) {
            j += 3;
            break;
        }
        j += 1;
    }
    while j + 2 <= b.len() {
        if j > 0
            && &b[j..j + 2] == b"EI"
            && is_ws(b[j - 1])
            && (j + 2 >= b.len() || is_ws(b[j + 2]))
        {
            *i = j + 2;
            return;
        }
        j += 1;
    }
    *i = b.len();
}

fn lex_seq(b: &[u8], i: &mut usize, in_arr: bool) -> Vec<Tok> {
    let mut out: Vec<Tok> = Vec::new();
    while *i < b.len() {
        let c = b[*i];
        match c {
            0 | 9 | 10 | 12 | 13 | 32 => *i += 1,
            b'%' => {
                while *i < b.len() && b[*i] != 10 && b[*i] != 13 {
                    *i += 1;
                }
            }
            b'[' => {
                *i += 1;
                let a = lex_seq(b, i, true);
                out.push(Tok::Arr(a));
            }
            b']' => {
                *i += 1;
                if in_arr {
                    return out;
                }
            }
            b'(' => {
                let s = lit_string(b, i);
                out.push(Tok::Str(s));
            }
            b'<' => {
                if b.get(*i + 1) == Some(&b'<') {
                    skip_dict(b, i);
                } else {
                    let s = hex_string(b, i);
                    out.push(Tok::Str(s));
                }
            }
            b'>' | b'{' | b'}' | b')' => *i += 1,
            b'/' => {
                *i += 1;
                let s = *i;
                while *i < b.len() && !is_delim(b[*i]) {
                    *i += 1;
                }
                out.push(Tok::Name(b[s..*i].to_vec()));
            }
            _ => {
                let s = *i;
                while *i < b.len() && !is_delim(b[*i]) {
                    *i += 1;
                }
                let w = &b[s..*i];
                if let Some(n) = parse_num(w) {
                    out.push(Tok::Num(n));
                } else if is(w, "BI") {
                    skip_inline_image(b, i);
                } else {
                    out.push(Tok::Op(w.to_vec()));
                }
            }
        }
    }
    out
}

fn lex(b: &[u8]) -> Vec<Tok> {
    let mut i = 0usize;
    lex_seq(b, &mut i, false)
}

// ----- PDF object helpers -----

fn res<'a>(doc: &'a Document, o: &'a Object) -> &'a Object {
    let mut cur = o;
    for _ in 0..16 {
        match cur {
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(n) => cur = n,
                Err(_) => return cur,
            },
            _ => return cur,
        }
    }
    cur
}

fn num(o: &Object) -> Option<f64> {
    match o {
        Object::Integer(i) => Some(*i as f64),
        Object::Real(r) => Some(*r as f64),
        _ => None,
    }
}

fn dget<'a>(doc: &'a Document, d: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    d.get(key).ok().map(|o| res(doc, o))
}

fn name_str(o: Option<&Object>) -> String {
    match o {
        Some(Object::Name(n)) => String::from_utf8_lossy(n).into_owned(),
        _ => String::new(),
    }
}

fn stream_data(doc: &Document, s: &Stream) -> Option<Vec<u8>> {
    use std::io::Read;
    let filters: Vec<Vec<u8>> = match s.dict.get(b"Filter").ok().map(|o| res(doc, o)) {
        None => Vec::new(),
        Some(Object::Name(n)) => vec![n.clone()],
        Some(Object::Array(a)) => a
            .iter()
            .filter_map(|x| match res(doc, x) {
                Object::Name(n) => Some(n.clone()),
                _ => None,
            })
            .collect(),
        _ => return None,
    };
    let mut data = s.content.clone();
    for f in filters {
        if f.as_slice() == b"FlateDecode" || f.as_slice() == b"Fl" {
            let mut out: Vec<u8> = Vec::new();
            let mut dec = flate2::read::ZlibDecoder::new(&data[..]);
            if dec.read_to_end(&mut out).is_err() && out.is_empty() {
                return None;
            }
            data = out;
        } else {
            return None;
        }
    }
    Some(data)
}

fn page_resources<'a>(doc: &'a Document, pid: ObjectId) -> Option<&'a Dictionary> {
    let mut cur = doc.get_dictionary(pid).ok()?;
    for _ in 0..32 {
        if let Some(Object::Dictionary(d)) = dget(doc, cur, b"Resources") {
            return Some(d);
        }
        match dget(doc, cur, b"Parent") {
            Some(Object::Dictionary(p)) => cur = p,
            _ => return None,
        }
    }
    None
}

fn page_box(doc: &Document, pid: ObjectId) -> (f64, f64, f64, f64) {
    let mut cur = match doc.get_dictionary(pid) {
        Ok(d) => d,
        Err(_) => return (0.0, 0.0, 595.0, 842.0),
    };
    for _ in 0..32 {
        if let Some(Object::Array(a)) = dget(doc, cur, b"MediaBox") {
            let v: Vec<f64> = a.iter().filter_map(|o| num(res(doc, o))).collect();
            if v.len() == 4 {
                return (
                    v[0].min(v[2]),
                    v[1].min(v[3]),
                    v[0].max(v[2]),
                    v[1].max(v[3]),
                );
            }
        }
        match dget(doc, cur, b"Parent") {
            Some(Object::Dictionary(p)) => cur = p,
            _ => break,
        }
    }
    (0.0, 0.0, 595.0, 842.0)
}

fn page_content(doc: &Document, pid: ObjectId) -> Vec<u8> {
    let d = match doc.get_dictionary(pid) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<u8> = Vec::new();
    match dget(doc, d, b"Contents") {
        Some(Object::Stream(s)) => {
            if let Some(x) = stream_data(doc, s) {
                out.extend(x);
            }
        }
        Some(Object::Array(a)) => {
            for o in a {
                if let Object::Stream(s) = res(doc, o) {
                    if let Some(x) = stream_data(doc, s) {
                        out.extend(x);
                        out.push(b'\n');
                    }
                }
            }
        }
        _ => {}
    }
    out
}

// ----- fonts -----

struct FontInfo {
    two_byte: bool,
    bold: bool,
    italic: bool,
    family: String,
    ok: bool,
    map: HashMap<u32, String>,
    widths: HashMap<u32, f64>,
    dw: f64,
}

impl FontInfo {
    fn width(&self, code: u32) -> f64 {
        self.widths.get(&code).copied().unwrap_or(self.dw)
    }
}

fn be(b: &[u8]) -> u32 {
    b.iter().fold(0u32, |a, &x| (a << 8) | x as u32)
}

fn utf16_units(d: &[u8]) -> Vec<u16> {
    if d.len() == 1 {
        vec![d[0] as u16]
    } else {
        d.chunks(2)
            .map(|c| {
                if c.len() == 2 {
                    ((c[0] as u16) << 8) | c[1] as u16
                } else {
                    c[0] as u16
                }
            })
            .collect()
    }
}

fn utf16(d: &[u8]) -> String {
    String::from_utf16_lossy(&utf16_units(d))
}

fn parse_cmap(data: &[u8], map: &mut HashMap<u32, String>) {
    let toks = lex(data);
    let mut mode = 0u8;
    let mut pend: Vec<&Tok> = Vec::new();
    for t in &toks {
        match t {
            Tok::Op(o) => {
                if is(o, "beginbfchar") {
                    mode = 1;
                    pend.clear();
                } else if is(o, "beginbfrange") {
                    mode = 2;
                    pend.clear();
                } else if is(o, "endbfchar") || is(o, "endbfrange") {
                    mode = 0;
                    pend.clear();
                }
            }
            Tok::Str(_) | Tok::Arr(_) if mode != 0 => {
                pend.push(t);
                if mode == 1 && pend.len() == 2 {
                    if let (Tok::Str(a), Tok::Str(b)) = (pend[0], pend[1]) {
                        map.insert(be(a), utf16(b));
                    }
                    pend.clear();
                } else if mode == 2 && pend.len() == 3 {
                    if let (Tok::Str(lo), Tok::Str(hi)) = (pend[0], pend[1]) {
                        let lo = be(lo);
                        let hi = be(hi).min(lo.saturating_add(0xFFFF));
                        match pend[2] {
                            Tok::Str(d) => {
                                let base = utf16_units(d);
                                if hi >= lo && !base.is_empty() {
                                    for k in 0..=(hi - lo) {
                                        let mut u = base.clone();
                                        if let Some(last) = u.last_mut() {
                                            *last = last.wrapping_add(k as u16);
                                        }
                                        map.insert(lo + k, String::from_utf16_lossy(&u));
                                    }
                                }
                            }
                            Tok::Arr(a) => {
                                for (k, x) in a.iter().enumerate() {
                                    if let Tok::Str(d) = x {
                                        map.insert(lo + k as u32, utf16(d));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    pend.clear();
                }
            }
            _ => {}
        }
    }
}

fn parse_w(doc: &Document, a: &[Object], widths: &mut HashMap<u32, f64>) {
    let items: Vec<&Object> = a.iter().map(|o| res(doc, o)).collect();
    let mut i = 0usize;
    while i < items.len() {
        let c = match num(items[i]) {
            Some(v) => v as u32,
            None => {
                i += 1;
                continue;
            }
        };
        if i + 1 >= items.len() {
            break;
        }
        match items[i + 1] {
            Object::Array(ws) => {
                for (k, w) in ws.iter().enumerate() {
                    if let Some(v) = num(res(doc, w)) {
                        widths.insert(c + k as u32, v / 1000.0);
                    }
                }
                i += 2;
            }
            other => {
                if i + 2 >= items.len() {
                    break;
                }
                let hi = num(other).unwrap_or(c as f64) as u32;
                if let Some(w) = num(items[i + 2]) {
                    let top = hi.min(c.saturating_add(3000));
                    let mut k = c;
                    while k <= top {
                        widths.insert(k, w / 1000.0);
                        k += 1;
                    }
                }
                i += 3;
            }
        }
    }
}

/// "ABCDEF+TimesNewRomanPS-BoldMT" -> "Times New Roman"
fn family_of(raw: &str) -> String {
    let mut b = raw;
    if b.len() > 7 && b.as_bytes()[6] == b'+' && b[..6].chars().all(|c| c.is_ascii_uppercase()) {
        b = &b[7..];
    }
    let b = b.split(|c| c == '-' || c == ',').next().unwrap_or(b);
    let low = b.to_lowercase();
    let map: [(&str, &str); 14] = [
        ("times", "Times New Roman"),
        ("helvetica", "Arial"),
        ("arial", "Arial"),
        ("courier", "Courier New"),
        ("cmtt", "Courier New"),
        ("cmss", "Arial"),
        ("cmsy", "Cambria Math"),
        ("cmmi", "Cambria Math"),
        ("cmex", "Cambria Math"),
        ("cmr", "Times New Roman"),
        ("cmbx", "Times New Roman"),
        ("cmti", "Times New Roman"),
        ("cmsl", "Times New Roman"),
        ("symbol", "Symbol"),
    ];
    for (k, v) in map {
        if low.starts_with(k) {
            if k == "arial" && low.contains("narrow") {
                return "Arial Narrow".into();
            }
            return v.to_string();
        }
    }
    let mut s = b.to_string();
    for suf in ["PSMT", "MT", "PS"] {
        if s.len() > suf.len() + 2 && s.ends_with(suf) {
            s.truncate(s.len() - suf.len());
            break;
        }
    }
    for suf in [
        "BoldItalic",
        "Bold",
        "Italic",
        "Oblique",
        "Regular",
        "Semibold",
        "Light",
    ] {
        if s.len() > suf.len() + 2 && s.ends_with(suf) {
            s.truncate(s.len() - suf.len());
            break;
        }
    }
    let mut out = String::new();
    let mut prev: Option<char> = None;
    for c in s.chars() {
        if let Some(p) = prev {
            if p.is_lowercase() && c.is_uppercase() {
                out.push(' ');
            }
        }
        out.push(c);
        prev = Some(c);
    }
    if out.trim().is_empty() {
        "Times New Roman".into()
    } else {
        out
    }
}

fn glyph_unicode(n: &str) -> Option<String> {
    if n.chars().count() == 1 {
        return Some(n.to_string());
    }
    if let Some(h) = n.strip_prefix("uni") {
        if h.len() >= 4 {
            if let Ok(v) = u32::from_str_radix(&h[..4], 16) {
                return char::from_u32(v).map(|c| c.to_string());
            }
        }
    }
    let t: &[(&str, &str)] = &[
        ("space", " "),
        ("period", "."),
        ("comma", ","),
        ("colon", ":"),
        ("semicolon", ";"),
        ("hyphen", "-"),
        ("minus", "−"),
        ("endash", "–"),
        ("emdash", "—"),
        ("underscore", "_"),
        ("slash", "/"),
        ("backslash", "\\"),
        ("parenleft", "("),
        ("parenright", ")"),
        ("bracketleft", "["),
        ("bracketright", "]"),
        ("braceleft", "{"),
        ("braceright", "}"),
        ("quotesingle", "'"),
        ("quotedbl", "\""),
        ("quoteleft", "‘"),
        ("quoteright", "’"),
        ("quotedblleft", "“"),
        ("quotedblright", "”"),
        ("bullet", "•"),
        ("ellipsis", "…"),
        ("exclam", "!"),
        ("question", "?"),
        ("numbersign", "#"),
        ("dollar", "$"),
        ("percent", "%"),
        ("ampersand", "&"),
        ("asterisk", "*"),
        ("plus", "+"),
        ("equal", "="),
        ("less", "<"),
        ("greater", ">"),
        ("at", "@"),
        ("asciitilde", "~"),
        ("asciicircum", "^"),
        ("grave", "`"),
        ("bar", "|"),
        ("fi", "fi"),
        ("fl", "fl"),
        ("ff", "ff"),
        ("ffi", "ffi"),
        ("ffl", "ffl"),
        ("zero", "0"),
        ("one", "1"),
        ("two", "2"),
        ("three", "3"),
        ("four", "4"),
        ("five", "5"),
        ("six", "6"),
        ("seven", "7"),
        ("eight", "8"),
        ("nine", "9"),
        ("degree", "°"),
        ("multiply", "×"),
        ("divide", "÷"),
        ("copyright", "©"),
        ("registered", "®"),
        ("trademark", "™"),
        ("section", "§"),
        ("paragraph", "¶"),
        ("dagger", "†"),
        ("Euro", "€"),
        ("sterling", "£"),
        ("yen", "¥"),
        ("cent", "¢"),
        ("alpha", "α"),
        ("beta", "β"),
        ("gamma", "γ"),
        ("delta", "δ"),
        ("mu", "μ"),
        ("pi", "π"),
        ("sigma", "σ"),
        ("summation", "∑"),
        ("arrowright", "→"),
        ("nbspace", " "),
        ("nonbreakingspace", " "),
    ];
    t.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string())
}

fn load_font(doc: &Document, fd: &Dictionary) -> FontInfo {
    let subtype = name_str(dget(doc, fd, b"Subtype"));
    let raw = name_str(dget(doc, fd, b"BaseFont"));
    let base = raw.to_lowercase();
    let two = subtype == "Type0";
    // font descriptor (for Type0 it lives on the descendant font)
    let mut desc: Option<&Dictionary> = match dget(doc, fd, b"FontDescriptor") {
        Some(Object::Dictionary(d)) => Some(d),
        _ => None,
    };
    if two && desc.is_none() {
        if let Some(Object::Array(a)) = dget(doc, fd, b"DescendantFonts") {
            if let Some(first) = a.first() {
                if let Object::Dictionary(dd) = res(doc, first) {
                    if let Some(Object::Dictionary(d)) = dget(doc, dd, b"FontDescriptor") {
                        desc = Some(d);
                    }
                }
            }
        }
    }
    let mut bold = base.contains("bold")
        || base.contains("black")
        || base.contains("heavy")
        || base.contains("semibold");
    let mut italic = base.contains("italic") || base.contains("oblique");
    if let Some(d) = desc {
        let flags = dget(doc, d, b"Flags").and_then(num).unwrap_or(0.0) as i64;
        if flags & 64 != 0 {
            italic = true;
        }
        if flags & 262144 != 0 {
            bold = true;
        }
        if dget(doc, d, b"ItalicAngle")
            .and_then(num)
            .map(|v| v.abs() > 1.0)
            .unwrap_or(false)
        {
            italic = true;
        }
        if dget(doc, d, b"FontWeight")
            .and_then(num)
            .map(|v| v >= 650.0)
            .unwrap_or(false)
        {
            bold = true;
        }
    }
    let mut f = FontInfo {
        two_byte: two,
        bold,
        italic,
        family: family_of(&raw),
        ok: true,
        map: HashMap::new(),
        widths: HashMap::new(),
        dw: if two { 1.0 } else { 0.5 },
    };
    // simple fonts without ToUnicode: honour /Encoding /Differences glyph names
    if !two {
        if let Some(Object::Dictionary(enc)) = dget(doc, fd, b"Encoding") {
            if let Some(Object::Array(diff)) = dget(doc, enc, b"Differences") {
                let mut code = 0u32;
                for o in diff {
                    match res(doc, o) {
                        Object::Integer(i) => code = *i as u32,
                        Object::Name(n) => {
                            if let Some(u) = glyph_unicode(&String::from_utf8_lossy(n)) {
                                f.map.insert(code, u);
                            }
                            code += 1;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if let Some(Object::Stream(s)) = dget(doc, fd, b"ToUnicode") {
        if let Some(data) = stream_data(doc, s) {
            parse_cmap(&data, &mut f.map);
        }
    }
    if two {
        if let Some(Object::Array(a)) = dget(doc, fd, b"DescendantFonts") {
            if let Some(first) = a.first() {
                if let Object::Dictionary(dd) = res(doc, first) {
                    if let Some(w) = dget(doc, dd, b"DW").and_then(num) {
                        f.dw = w / 1000.0;
                    }
                    if let Some(Object::Array(wa)) = dget(doc, dd, b"W") {
                        parse_w(doc, wa, &mut f.widths);
                    }
                }
            }
        }
        if f.map.is_empty() {
            f.ok = false; // cannot turn the glyph codes into text
        }
    } else {
        let first = dget(doc, fd, b"FirstChar").and_then(num).unwrap_or(0.0) as u32;
        if let Some(Object::Array(a)) = dget(doc, fd, b"Widths") {
            for (k, w) in a.iter().enumerate() {
                if let Some(v) = num(res(doc, w)) {
                    f.widths.insert(first + k as u32, v / 1000.0);
                }
            }
        }
    }
    f
}

fn win(x: u8) -> String {
    let s = match x {
        0x80 => "€",
        0x85 => "…",
        0x91 => "‘",
        0x92 => "’",
        0x93 => "“",
        0x94 => "”",
        0x95 => "•",
        0x96 => "–",
        0x97 => "—",
        0x99 => "™",
        0xA0 => " ",
        0..=0x1F => "",
        _ => return char::from(x).to_string(),
    };
    s.to_string()
}

fn decode(f: &FontInfo, b: &[u8]) -> Vec<(u32, String)> {
    let mut v: Vec<(u32, String)> = Vec::new();
    if f.two_byte {
        for c in b.chunks(2) {
            let code = if c.len() == 2 {
                ((c[0] as u32) << 8) | c[1] as u32
            } else {
                c[0] as u32
            };
            v.push((code, f.map.get(&code).cloned().unwrap_or_default()));
        }
    } else {
        for &x in b {
            let code = x as u32;
            let s = match f.map.get(&code) {
                Some(s) => s.clone(),
                None => win(x),
            };
            v.push((code, s));
        }
    }
    v
}

// ----- reading the text of one page -----

// ----- reading one page: text, pictures, ruling lines and colour fills -----

struct Run {
    x0: f64,
    x1: f64,
    y: f64,
    size: f64,
    bold: bool,
    italic: bool,
    color: u32,
    font: String,
    invisible: bool,
    text: String,
}

struct TS {
    ctm: [f64; 6],
    tm: [f64; 6],
    tlm: [f64; 6],
    fs: f64,
    tc: f64,
    tw: f64,
    th: f64,
    tl: f64,
    rise: f64,
    tr: i64,
    fill: u32,
}

enum Piece<'a> {
    S(&'a [u8]),
    N(f64),
}

const ID: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

fn mul(a: &[f64; 6], b: &[f64; 6]) -> [f64; 6] {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn tp(m: &[f64; 6], x: f64, y: f64) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

fn nums(args: &[&Tok]) -> Vec<f64> {
    args.iter()
        .filter_map(|t| if let Tok::Num(n) = t { Some(*n) } else { None })
        .collect()
}

fn next_line(st: &mut TS) {
    st.tlm = mul(&[1.0, 0.0, 0.0, 1.0, 0.0, -st.tl], &st.tlm);
    st.tm = st.tlm;
}

fn fix_symbol_chars(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{F0B7}' | '\u{F06C}' | '\u{F076}' => '•',
            '\u{F0A7}' | '\u{F0FC}' => '▪',
            '\u{F0D8}' => '➢',
            '\u{F02D}' => '-',
            other => other,
        })
        .collect()
}

fn show(st: &mut TS, f: &FontInfo, pieces: &[Piece], runs: &mut Vec<Run>) {
    let d0 = mul(&mul(&[1.0, 0.0, 0.0, 1.0, 0.0, st.rise], &st.tm), &st.ctm);
    let size = st.fs.abs() * (d0[2] * d0[2] + d0[3] * d0[3]).sqrt();
    let mut text = String::new();
    for p in pieces {
        match p {
            Piece::N(n) => {
                let adv = -n / 1000.0 * st.fs * st.th;
                st.tm = mul(&[1.0, 0.0, 0.0, 1.0, adv, 0.0], &st.tm);
                if *n < -180.0 && !text.ends_with(' ') && !text.is_empty() {
                    text.push(' ');
                }
            }
            Piece::S(b) => {
                for (code, s) in decode(f, b) {
                    text.push_str(&s);
                    let single_space = !f.two_byte && code == 32;
                    let adv =
                        (f.width(code) * st.fs + st.tc + if single_space { st.tw } else { 0.0 })
                            * st.th;
                    st.tm = mul(&[1.0, 0.0, 0.0, 1.0, adv, 0.0], &st.tm);
                }
            }
        }
    }
    let d1 = mul(&mul(&[1.0, 0.0, 0.0, 1.0, 0.0, st.rise], &st.tm), &st.ctm);
    let rotated = d0[1].abs() > d0[0].abs();
    if text.is_empty() || rotated || size < 1.0 {
        return;
    }
    runs.push(Run {
        x0: d0[4],
        x1: d1[4].max(d0[4]),
        y: d0[5],
        size,
        bold: f.bold,
        italic: f.italic,
        color: st.fill,
        font: f.family.clone(),
        invisible: st.tr == 3,
        text: fix_symbol_chars(&text),
    });
}

#[derive(Clone)]
struct Img {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    key: usize,
}

#[derive(Clone)]
struct Rule {
    horiz: bool,
    at: f64,
    lo: f64,
    hi: f64,
}

#[derive(Clone)]
struct Fill {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    color: u32,
}

#[derive(Default)]
struct PageData {
    runs: Vec<Run>,
    imgs: Vec<Img>,
    rules: Vec<Rule>,
    fills: Vec<Fill>,
    skipped: usize,
}

struct Media {
    bytes: Vec<u8>,
    ext: &'static str,
}

#[derive(Default)]
struct Store {
    media: Vec<Media>,
    by_id: HashMap<ObjectId, Option<usize>>,
}

impl Store {
    fn image(&mut self, doc: &Document, id: Option<ObjectId>, s: &Stream) -> Option<usize> {
        if let Some(i) = id {
            if let Some(v) = self.by_id.get(&i) {
                return *v;
            }
        }
        let r = extract_image(doc, s).map(|m| {
            self.media.push(m);
            self.media.len() - 1
        });
        if let Some(i) = id {
            self.by_id.insert(i, r);
        }
        r
    }
}

// ----- pictures -----

struct CsInfo {
    n: usize,
    kind: u8, // 0 indexed, 1 gray, 3 rgb, 4 cmyk
    pal: Vec<[u8; 3]>,
}

fn dict_int(doc: &Document, d: &Dictionary, key: &[u8]) -> Option<i64> {
    dget(doc, d, key).and_then(num).map(|v| v as i64)
}

fn filters_of(doc: &Document, d: &Dictionary) -> Vec<String> {
    let o = d.get(b"Filter").ok().or_else(|| d.get(b"F").ok());
    match o.map(|o| res(doc, o)) {
        None => Vec::new(),
        Some(Object::Name(n)) => vec![String::from_utf8_lossy(n).into_owned()],
        Some(Object::Array(a)) => a
            .iter()
            .filter_map(|x| match res(doc, x) {
                Object::Name(n) => Some(String::from_utf8_lossy(n).into_owned()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn cs_by_name(n: &str) -> Option<CsInfo> {
    let (k, c) = match n {
        "DeviceGray" | "G" | "CalGray" => (1u8, 1usize),
        "DeviceRGB" | "RGB" | "CalRGB" => (3, 3),
        "DeviceCMYK" | "CMYK" => (4, 4),
        _ => return None,
    };
    Some(CsInfo {
        n: c,
        kind: k,
        pal: Vec::new(),
    })
}

fn cmyk_rgb(c: u8, m: u8, y: u8, k: u8) -> [u8; 3] {
    let f = |v: u8| (((255 - v as u32) * (255 - k as u32)) / 255) as u8;
    [f(c), f(m), f(y)]
}

fn cs_info(doc: &Document, o: &Object) -> Option<CsInfo> {
    match res(doc, o) {
        Object::Name(n) => cs_by_name(&String::from_utf8_lossy(n)),
        Object::Array(a) => {
            let first = name_str(a.first().map(|x| res(doc, x)));
            match first.as_str() {
                "ICCBased" => {
                    if let Some(Object::Stream(st)) = a.get(1).map(|x| res(doc, x)) {
                        match dict_int(doc, &st.dict, b"N")? {
                            1 => cs_by_name("DeviceGray"),
                            3 => cs_by_name("DeviceRGB"),
                            4 => cs_by_name("DeviceCMYK"),
                            _ => None,
                        }
                    } else {
                        None
                    }
                }
                "Indexed" | "I" => {
                    let base = cs_info(doc, a.get(1)?)?;
                    let hival = num(res(doc, a.get(2)?))? as usize;
                    let lut: Vec<u8> = match res(doc, a.get(3)?) {
                        Object::String(b, _) => b.clone(),
                        Object::Stream(st) => stream_data(doc, st)?,
                        _ => return None,
                    };
                    let mut pal = Vec::new();
                    for i in 0..=hival.min(255) {
                        let o = i * base.n;
                        if o + base.n > lut.len() {
                            break;
                        }
                        let c = &lut[o..o + base.n];
                        pal.push(match base.kind {
                            1 => [c[0]; 3],
                            3 => [c[0], c[1], c[2]],
                            4 => cmyk_rgb(c[0], c[1], c[2], c[3]),
                            _ => [0; 3],
                        });
                    }
                    Some(CsInfo { n: 1, kind: 0, pal })
                }
                other => cs_by_name(other),
            }
        }
        _ => None,
    }
}

fn unpredict(data: Vec<u8>, pred: i64, colors: usize, bpc: usize, cols: usize) -> Vec<u8> {
    if pred < 10 && pred != 2 {
        return data;
    }
    let bpp = ((colors * bpc) + 7) / 8;
    let rowlen = (colors * bpc * cols + 7) / 8;
    if rowlen == 0 {
        return data;
    }
    if pred == 2 {
        if bpc != 8 {
            return data;
        }
        let mut out = data;
        for row in out.chunks_mut(rowlen) {
            for i in bpp..row.len() {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        return out;
    }
    let stride = rowlen + 1;
    let nrows = data.len() / stride;
    let mut out: Vec<u8> = Vec::with_capacity(nrows * rowlen);
    let mut prev = vec![0u8; rowlen];
    for r in 0..nrows {
        let ft = data[r * stride];
        let mut row = data[r * stride + 1..r * stride + 1 + rowlen].to_vec();
        match ft {
            1 => {
                for i in bpp..rowlen {
                    row[i] = row[i].wrapping_add(row[i - bpp]);
                }
            }
            2 => {
                for i in 0..rowlen {
                    row[i] = row[i].wrapping_add(prev[i]);
                }
            }
            3 => {
                for i in 0..rowlen {
                    let l = if i >= bpp { row[i - bpp] as u16 } else { 0 };
                    row[i] = row[i].wrapping_add(((l + prev[i] as u16) / 2) as u8);
                }
            }
            4 => {
                for i in 0..rowlen {
                    let a = if i >= bpp { row[i - bpp] as i32 } else { 0 };
                    let b = prev[i] as i32;
                    let c = if i >= bpp { prev[i - bpp] as i32 } else { 0 };
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    let pr = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    row[i] = row[i].wrapping_add(pr as u8);
                }
            }
            _ => {}
        }
        out.extend_from_slice(&row);
        prev = row;
    }
    out
}

fn sample_at(row: &[u8], idx: usize, bpc: usize) -> u32 {
    match bpc {
        8 => *row.get(idx).unwrap_or(&0) as u32,
        16 => *row.get(idx * 2).unwrap_or(&0) as u32,
        _ => {
            let bit = idx * bpc;
            let byte = *row.get(bit / 8).unwrap_or(&0) as u32;
            let shift = 8 - bpc - (bit % 8);
            (byte >> shift) & ((1u32 << bpc) - 1)
        }
    }
}

fn to_rgb(w: usize, h: usize, bpc: usize, cs: &CsInfo, data: &[u8]) -> Option<Vec<u8>> {
    if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
        return None;
    }
    let n = cs.n;
    let rowlen = (w * n * bpc + 7) / 8;
    if rowlen == 0 {
        return None;
    }
    let maxv = if bpc == 16 { 255 } else { (1u32 << bpc) - 1 };
    let mut out = vec![255u8; w * h * 3];
    for y in 0..h {
        let start = y * rowlen;
        if start >= data.len() {
            break;
        }
        let row = &data[start..data.len().min(start + rowlen)];
        for x in 0..w {
            let mut c = [0u32; 4];
            for k in 0..n.min(4) {
                c[k] = sample_at(row, x * n + k, bpc);
            }
            let rgb: [u8; 3] = match cs.kind {
                0 => *cs.pal.get(c[0] as usize).unwrap_or(&[0, 0, 0]),
                1 => {
                    let v = (c[0] * 255 / maxv) as u8;
                    [v, v, v]
                }
                3 => [
                    (c[0] * 255 / maxv) as u8,
                    (c[1] * 255 / maxv) as u8,
                    (c[2] * 255 / maxv) as u8,
                ],
                _ => cmyk_rgb(
                    (c[0] * 255 / maxv) as u8,
                    (c[1] * 255 / maxv) as u8,
                    (c[2] * 255 / maxv) as u8,
                    (c[3] * 255 / maxv) as u8,
                ),
            };
            let o = (y * w + x) * 3;
            out[o..o + 3].copy_from_slice(&rgb);
        }
    }
    Some(out)
}

fn load_raster(doc: &Document, s: &Stream) -> Option<(u32, u32, Vec<u8>)> {
    let w = dict_int(doc, &s.dict, b"Width").or_else(|| dict_int(doc, &s.dict, b"W"))? as usize;
    let h = dict_int(doc, &s.dict, b"Height").or_else(|| dict_int(doc, &s.dict, b"H"))? as usize;
    if w == 0 || h == 0 || w * h > 60_000_000 {
        return None;
    }
    let filters = filters_of(doc, &s.dict);
    if filters.len() == 1 && (filters[0] == "DCTDecode" || filters[0] == "DCT") {
        let img = ImageReader::with_format(Cursor::new(&s.content[..]), ImageFormat::Jpeg)
            .decode()
            .ok()?
            .to_rgb8();
        let (iw, ih) = img.dimensions();
        return Some((iw, ih, img.into_raw()));
    }
    if filters.iter().any(|f| f != "FlateDecode" && f != "Fl") {
        return None;
    }
    let raw = stream_data(doc, s)?;
    let cs = match s.dict.get(b"ColorSpace").ok() {
        Some(o) => cs_info(doc, o)?,
        None => cs_by_name("DeviceGray")?,
    };
    let bpc = dict_int(doc, &s.dict, b"BitsPerComponent").unwrap_or(8) as usize;
    let parms: Option<&Dictionary> = match s.dict.get(b"DecodeParms").ok().map(|o| res(doc, o)) {
        Some(Object::Dictionary(d)) => Some(d),
        Some(Object::Array(a)) => a.iter().rev().find_map(|x| match res(doc, x) {
            Object::Dictionary(d) => Some(d),
            _ => None,
        }),
        _ => None,
    };
    let (pred, cols) = match parms {
        Some(d) => (
            dict_int(doc, d, b"Predictor").unwrap_or(1),
            dict_int(doc, d, b"Columns").unwrap_or(w as i64) as usize,
        ),
        None => (1, w),
    };
    let raw = unpredict(raw, pred, cs.n, bpc, cols);
    let mut rgb = to_rgb(w, h, bpc, &cs, &raw)?;
    // /Decode [1 0 ...] means the samples are inverted
    if cs.kind != 0 {
        if let Some(Object::Array(d)) = dget(doc, &s.dict, b"Decode") {
            let v: Vec<f64> = d.iter().filter_map(|x| num(res(doc, x))).collect();
            if v.len() >= 2 && v[0] > v[1] {
                for b in rgb.iter_mut() {
                    *b = 255 - *b;
                }
            }
        }
    }
    Some((w as u32, h as u32, rgb))
}

fn extract_image(doc: &Document, s: &Stream) -> Option<Media> {
    if matches!(
        dget(doc, &s.dict, b"ImageMask"),
        Some(Object::Boolean(true))
    ) {
        return None;
    }
    let filters = filters_of(doc, &s.dict);
    let smask = match dget(doc, &s.dict, b"SMask") {
        Some(Object::Stream(m)) => Some(m),
        _ => None,
    };
    if filters.len() == 1 && (filters[0] == "DCTDecode" || filters[0] == "DCT") && smask.is_none() {
        let cs = s.dict.get(b"ColorSpace").ok().and_then(|o| cs_info(doc, o));
        if cs.map(|c| c.kind == 1 || c.kind == 3).unwrap_or(false) {
            return Some(Media {
                bytes: s.content.clone(),
                ext: "jpeg",
            });
        }
    }
    let (w, h, rgb) = load_raster(doc, s)?;
    let alpha: Option<Vec<u8>> = smask
        .and_then(|m| load_raster(doc, m))
        .map(|(mw, mh, mrgb)| {
            let mut a = vec![255u8; (w * h) as usize];
            for y in 0..h {
                let sy = (y as u64 * mh as u64 / h as u64) as usize;
                for x in 0..w {
                    let sx = (x as u64 * mw as u64 / w as u64) as usize;
                    a[(y * w + x) as usize] = mrgb[(sy * mw as usize + sx) * 3];
                }
            }
            a
        });
    let img = if let Some(a) = alpha {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for i in 0..(w * h) as usize {
            rgba.extend_from_slice(&rgb[i * 3..i * 3 + 3]);
            rgba.push(a[i]);
        }
        DynamicImage::ImageRgba8(image::RgbaImage::from_raw(w, h, rgba)?)
    } else {
        DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, rgb)?)
    };
    let mut buf: Vec<u8> = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .ok()?;
    Some(Media {
        bytes: buf,
        ext: "png",
    })
}

// ----- the content-stream interpreter -----

enum PSeg {
    Rect(f64, f64, f64, f64),
    Line(f64, f64, f64, f64),
}

fn gray_u32(v: f64) -> u32 {
    let g = (v.max(0.0).min(1.0) * 255.0).round() as u32;
    (g << 16) | (g << 8) | g
}

fn rgb_u32(r: f64, g: f64, b: f64) -> u32 {
    let f = |v: f64| (v.max(0.0).min(1.0) * 255.0).round() as u32;
    (f(r) << 16) | (f(g) << 8) | f(b)
}

fn cmyk_u32(c: f64, m: f64, y: f64, k: f64) -> u32 {
    rgb_u32(
        (1.0 - c) * (1.0 - k),
        (1.0 - m) * (1.0 - k),
        (1.0 - y) * (1.0 - k),
    )
}

fn near_white(c: u32) -> bool {
    ((c >> 16) & 255) >= 0xF4 && ((c >> 8) & 255) >= 0xF4 && (c & 255) >= 0xF4
}

fn paint_path(
    path: &[PSeg],
    ctm: &[f64; 6],
    fill: bool,
    stroke: bool,
    color: u32,
    out: &mut PageData,
) {
    for seg in path {
        match *seg {
            PSeg::Rect(x, y, w, h) => {
                let (ax, ay) = tp(ctm, x, y);
                let (bx, by) = tp(ctm, x + w, y + h);
                let (x0, x1) = (ax.min(bx), ax.max(bx));
                let (y0, y1) = (ay.min(by), ay.max(by));
                let (rw, rh) = (x1 - x0, y1 - y0);
                if fill {
                    if rw <= 2.6 && rh >= 3.0 {
                        if !near_white(color) {
                            out.rules.push(Rule {
                                horiz: false,
                                at: (x0 + x1) / 2.0,
                                lo: y0,
                                hi: y1,
                            });
                        }
                    } else if rh <= 2.6 && rw >= 3.0 {
                        if !near_white(color) {
                            out.rules.push(Rule {
                                horiz: true,
                                at: (y0 + y1) / 2.0,
                                lo: x0,
                                hi: x1,
                            });
                        }
                    } else if rw > 2.6 && rh > 2.6 && !near_white(color) {
                        out.fills.push(Fill {
                            x0,
                            y0,
                            x1,
                            y1,
                            color,
                        });
                    }
                }
                if stroke && rw > 0.5 && rh > 0.5 {
                    out.rules.push(Rule {
                        horiz: true,
                        at: y0,
                        lo: x0,
                        hi: x1,
                    });
                    out.rules.push(Rule {
                        horiz: true,
                        at: y1,
                        lo: x0,
                        hi: x1,
                    });
                    out.rules.push(Rule {
                        horiz: false,
                        at: x0,
                        lo: y0,
                        hi: y1,
                    });
                    out.rules.push(Rule {
                        horiz: false,
                        at: x1,
                        lo: y0,
                        hi: y1,
                    });
                }
            }
            PSeg::Line(ax, ay, bx, by) => {
                if !stroke {
                    continue;
                }
                let (x0, y0) = tp(ctm, ax, ay);
                let (x1, y1) = tp(ctm, bx, by);
                if (y1 - y0).abs() < 0.8 && (x1 - x0).abs() >= 3.0 {
                    out.rules.push(Rule {
                        horiz: true,
                        at: (y0 + y1) / 2.0,
                        lo: x0.min(x1),
                        hi: x0.max(x1),
                    });
                } else if (x1 - x0).abs() < 0.8 && (y1 - y0).abs() >= 3.0 {
                    out.rules.push(Rule {
                        horiz: false,
                        at: (x0 + x1) / 2.0,
                        lo: y0.min(y1),
                        hi: y0.max(y1),
                    });
                }
            }
        }
    }
}

fn interp<'a>(
    doc: &'a Document,
    store: &mut Store,
    content: &[u8],
    rd: Option<&'a Dictionary>,
    base: [f64; 6],
    depth: usize,
    out: &mut PageData,
) {
    let toks = lex(content);
    let mut fonts: HashMap<Vec<u8>, FontInfo> = HashMap::new();
    let mut xobjs: Option<&'a Dictionary> = None;
    if let Some(r) = rd {
        if let Some(Object::Dictionary(fd)) = dget(doc, r, b"Font") {
            for (name, obj) in fd.iter() {
                if let Object::Dictionary(d) = res(doc, obj) {
                    fonts.insert(name.clone(), load_font(doc, d));
                }
            }
        }
        if let Some(Object::Dictionary(xd)) = dget(doc, r, b"XObject") {
            xobjs = Some(xd);
        }
    }
    let mut st = TS {
        ctm: base,
        tm: ID,
        tlm: ID,
        fs: 1.0,
        tc: 0.0,
        tw: 0.0,
        th: 1.0,
        tl: 0.0,
        rise: 0.0,
        tr: 0,
        fill: 0,
    };
    let mut stack: Vec<([f64; 6], u32)> = Vec::new();
    let mut cur: Option<&FontInfo> = None;
    let mut args: Vec<&Tok> = Vec::new();
    let mut path: Vec<PSeg> = Vec::new();
    let mut cp = (0.0f64, 0.0f64);
    let mut sp = (0.0f64, 0.0f64);

    for t in &toks {
        match t {
            Tok::Op(op) => {
                let n = nums(&args);
                let n0 = n.first().copied().unwrap_or(0.0);
                match op.as_slice() {
                    b"q" => stack.push((st.ctm, st.fill)),
                    b"Q" => {
                        if let Some((m, f)) = stack.pop() {
                            st.ctm = m;
                            st.fill = f;
                        }
                    }
                    b"cm" => {
                        if n.len() >= 6 {
                            st.ctm = mul(&[n[0], n[1], n[2], n[3], n[4], n[5]], &st.ctm);
                        }
                    }
                    b"g" => st.fill = gray_u32(n0),
                    b"rg" => {
                        if n.len() >= 3 {
                            st.fill = rgb_u32(n[0], n[1], n[2]);
                        }
                    }
                    b"k" => {
                        if n.len() >= 4 {
                            st.fill = cmyk_u32(n[0], n[1], n[2], n[3]);
                        }
                    }
                    b"sc" | b"scn" => match n.len() {
                        1 => st.fill = gray_u32(n0),
                        3 => st.fill = rgb_u32(n[0], n[1], n[2]),
                        4 => st.fill = cmyk_u32(n[0], n[1], n[2], n[3]),
                        _ => {}
                    },
                    // ----- paths -----
                    b"re" => {
                        if n.len() >= 4 {
                            path.push(PSeg::Rect(n[0], n[1], n[2], n[3]));
                        }
                    }
                    b"m" => {
                        if n.len() >= 2 {
                            cp = (n[0], n[1]);
                            sp = cp;
                        }
                    }
                    b"l" => {
                        if n.len() >= 2 {
                            path.push(PSeg::Line(cp.0, cp.1, n[0], n[1]));
                            cp = (n[0], n[1]);
                        }
                    }
                    b"h" => {
                        path.push(PSeg::Line(cp.0, cp.1, sp.0, sp.1));
                        cp = sp;
                    }
                    b"c" | b"v" | b"y" => {
                        if n.len() >= 2 {
                            cp = (n[n.len() - 2], n[n.len() - 1]);
                        }
                    }
                    b"S" | b"s" => {
                        paint_path(&path, &st.ctm, false, true, st.fill, out);
                        path.clear();
                    }
                    b"f" | b"F" | b"f*" => {
                        paint_path(&path, &st.ctm, true, false, st.fill, out);
                        path.clear();
                    }
                    b"B" | b"B*" | b"b" | b"b*" => {
                        paint_path(&path, &st.ctm, true, true, st.fill, out);
                        path.clear();
                    }
                    b"n" => path.clear(),
                    // ----- text -----
                    b"BT" => {
                        st.tm = ID;
                        st.tlm = ID;
                    }
                    b"Tf" => {
                        if let Some(Tok::Name(nm)) = args.first().copied() {
                            cur = fonts.get(nm.as_slice());
                        }
                        st.fs = n0;
                    }
                    b"Tr" => st.tr = n0 as i64,
                    b"Tc" => st.tc = n0,
                    b"Tw" => st.tw = n0,
                    b"Tz" => st.th = n0 / 100.0,
                    b"TL" => st.tl = n0,
                    b"Ts" => st.rise = n0,
                    b"Td" => {
                        if n.len() >= 2 {
                            st.tlm = mul(&[1.0, 0.0, 0.0, 1.0, n[0], n[1]], &st.tlm);
                            st.tm = st.tlm;
                        }
                    }
                    b"TD" => {
                        if n.len() >= 2 {
                            st.tl = -n[1];
                            st.tlm = mul(&[1.0, 0.0, 0.0, 1.0, n[0], n[1]], &st.tlm);
                            st.tm = st.tlm;
                        }
                    }
                    b"Tm" => {
                        if n.len() >= 6 {
                            st.tm = [n[0], n[1], n[2], n[3], n[4], n[5]];
                            st.tlm = st.tm;
                        }
                    }
                    b"T*" => next_line(&mut st),
                    b"Tj" | b"'" | b"\"" => {
                        if op.as_slice() == b"'" {
                            next_line(&mut st);
                        } else if op.as_slice() == b"\"" {
                            if n.len() >= 2 {
                                st.tw = n[0];
                                st.tc = n[1];
                            }
                            next_line(&mut st);
                        }
                        if let Some(Tok::Str(s)) = args.last().copied() {
                            match cur {
                                Some(f) if f.ok => {
                                    show(&mut st, f, &[Piece::S(s.as_slice())], &mut out.runs)
                                }
                                Some(_) => out.skipped += 1,
                                None => {}
                            }
                        }
                    }
                    b"TJ" => {
                        if let Some(Tok::Arr(a)) = args.first().copied() {
                            let pieces: Vec<Piece> = a
                                .iter()
                                .filter_map(|x| match x {
                                    Tok::Str(s) => Some(Piece::S(s.as_slice())),
                                    Tok::Num(v) => Some(Piece::N(*v)),
                                    _ => None,
                                })
                                .collect();
                            match cur {
                                Some(f) if f.ok => show(&mut st, f, &pieces, &mut out.runs),
                                Some(_) => out.skipped += 1,
                                None => {}
                            }
                        }
                    }
                    // ----- pictures and forms -----
                    b"Do" => {
                        if let (Some(Tok::Name(nm)), Some(xd)) = (args.first().copied(), xobjs) {
                            if let Ok(o) = xd.get(nm.as_slice()) {
                                let id = if let Object::Reference(i) = o {
                                    Some(*i)
                                } else {
                                    None
                                };
                                if let Object::Stream(s) = res(doc, o) {
                                    let sub = name_str(s.dict.get(b"Subtype").ok());
                                    if sub == "Image" {
                                        let m = st.ctm;
                                        let pts = [
                                            tp(&m, 0.0, 0.0),
                                            tp(&m, 1.0, 0.0),
                                            tp(&m, 0.0, 1.0),
                                            tp(&m, 1.0, 1.0),
                                        ];
                                        let x0 = pts.iter().map(|p| p.0).fold(f64::MAX, f64::min);
                                        let x1 = pts.iter().map(|p| p.0).fold(f64::MIN, f64::max);
                                        let y0 = pts.iter().map(|p| p.1).fold(f64::MAX, f64::min);
                                        let y1 = pts.iter().map(|p| p.1).fold(f64::MIN, f64::max);
                                        if x1 - x0 >= 3.0 && y1 - y0 >= 3.0 {
                                            if let Some(key) = store.image(doc, id, s) {
                                                out.imgs.push(Img {
                                                    x0,
                                                    y0,
                                                    x1,
                                                    y1,
                                                    key,
                                                });
                                            }
                                        }
                                    } else if sub == "Form" && depth < 4 {
                                        let mat: Vec<f64> = match dget(doc, &s.dict, b"Matrix") {
                                            Some(Object::Array(a)) => {
                                                a.iter().filter_map(|x| num(res(doc, x))).collect()
                                            }
                                            _ => Vec::new(),
                                        };
                                        let fm = if mat.len() == 6 {
                                            [mat[0], mat[1], mat[2], mat[3], mat[4], mat[5]]
                                        } else {
                                            ID
                                        };
                                        let frd = match dget(doc, &s.dict, b"Resources") {
                                            Some(Object::Dictionary(d)) => Some(d),
                                            _ => rd,
                                        };
                                        if let Some(data) = stream_data(doc, s) {
                                            interp(
                                                doc,
                                                store,
                                                &data,
                                                frd,
                                                mul(&fm, &st.ctm),
                                                depth + 1,
                                                out,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                args.clear();
            }
            other => {
                args.push(other);
                if args.len() > 64 {
                    args.remove(0);
                }
            }
        }
    }
}

fn page_data(doc: &Document, store: &mut Store, pid: ObjectId) -> PageData {
    let content = page_content(doc, pid);
    let mut out = PageData::default();
    interp(
        doc,
        store,
        &content,
        page_resources(doc, pid),
        ID,
        0,
        &mut out,
    );
    out
}

// ----- lines and paragraphs -----

#[derive(Clone)]
struct Seg {
    text: String,
    size: f64,
    bold: bool,
    italic: bool,
    color: u32,
    font: String,
}

struct Line {
    page: usize,
    y: f64,
    x0: f64,
    x1: f64,
    size: f64,
    bold: bool,
    segs: Vec<Seg>,
    text: String,
    tabs: Vec<f64>,
    lead: Option<f64>, // text start after a bullet / number
    rtab: Option<f64>, // right tab with dot leader (contents lists)
}

fn push_seg(segs: &mut Vec<Seg>, text: &mut String, s: &str, r: &Run) {
    if s.is_empty() {
        return;
    }
    text.push_str(s);
    if let Some(l) = segs.last_mut() {
        if (l.size - r.size).abs() < 0.3
            && l.bold == r.bold
            && l.italic == r.italic
            && l.color == r.color
            && l.font == r.font
        {
            l.text.push_str(s);
            return;
        }
    }
    segs.push(Seg {
        text: s.to_string(),
        size: r.size,
        bold: r.bold,
        italic: r.italic,
        color: r.color,
        font: r.font.clone(),
    });
}

fn is_marker(t: &str) -> bool {
    let t = t.trim();
    let n = t.chars().count();
    if n == 0 || n > 4 {
        return false;
    }
    let c0 = t.chars().next().unwrap_or(' ');
    if n == 1 && "•●▪◦■□▸►‣➢-–—*".contains(c0) {
        return true;
    }
    if t.chars().all(|c| c.is_ascii_digit() || c == '.')
        && t.chars().any(|c| c.is_ascii_digit())
        && n >= 2
    {
        return true;
    }
    let last = t.chars().last().unwrap_or(' ');
    if n >= 2 && (last == '.' || last == ')') {
        let body = &t[..t.len() - last.len_utf8()];
        return body
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase());
    }
    false
}

fn rcopy(r: &Run, text: String, x0: f64, x1: f64) -> Run {
    Run {
        x0,
        x1,
        y: r.y,
        size: r.size,
        bold: r.bold,
        italic: r.italic,
        color: r.color,
        font: r.font.clone(),
        invisible: r.invisible,
        text,
    }
}

fn is_leader_text(t: &str) -> bool {
    let t = t.trim();
    t.chars().count() >= 4
        && t.chars()
            .all(|c| c == '.' || c == ' ' || c == '…' || c == '·')
        && t.chars().filter(|c| *c != ' ').count() >= 4
}

/// "Title . . . . . 12" inside one run -> title, leader dots, number
fn split_leaders(runs: Vec<Run>) -> Vec<Run> {
    let mut out = Vec::new();
    for r in runs {
        let cs: Vec<char> = r.text.chars().collect();
        let mut start = None;
        let mut i = 0;
        while i < cs.len() {
            if cs[i] == '.' {
                let mut j = i;
                let mut dots = 0;
                while j < cs.len() && (cs[j] == '.' || cs[j] == ' ') {
                    if cs[j] == '.' {
                        dots += 1;
                    }
                    j += 1;
                }
                if dots >= 5 {
                    start = Some((i, j));
                    break;
                }
                i = j.max(i + 1);
            } else {
                i += 1;
            }
        }
        match start {
            Some((a, b)) if !(a == 0 && b == cs.len()) => {
                let w = (r.x1 - r.x0) / cs.len().max(1) as f64;
                let before: String = cs[..a].iter().collect();
                let after: String = cs[b..].iter().collect();
                if !before.trim().is_empty() {
                    out.push(rcopy(
                        &r,
                        before.trim_end().to_string(),
                        r.x0,
                        r.x0 + w * a as f64,
                    ));
                }
                out.push(rcopy(
                    &r,
                    ".....".to_string(),
                    r.x0 + w * a as f64,
                    r.x0 + w * b as f64,
                ));
                if !after.trim().is_empty() {
                    out.push(rcopy(
                        &r,
                        after.trim_start().to_string(),
                        r.x0 + w * b as f64,
                        r.x1,
                    ));
                }
            }
            _ => out.push(r),
        }
    }
    out
}

fn build_lines(runs: Vec<Run>, page: usize) -> Vec<Line> {
    let mut runs = split_leaders(runs);
    runs.sort_by(|a, b| b.y.partial_cmp(&a.y).unwrap_or(std::cmp::Ordering::Equal));
    let mut groups: Vec<Vec<Run>> = Vec::new();
    for r in runs {
        let join = match groups.last() {
            Some(g) => (g[0].y - r.y).abs() < 0.4 * g[0].size.min(r.size).max(1.0),
            None => false,
        };
        if join {
            if let Some(g) = groups.last_mut() {
                g.push(r);
            }
        } else {
            groups.push(vec![r]);
        }
    }
    let mut out: Vec<Line> = Vec::new();
    for mut g in groups {
        g.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal));
        // text drawn twice at the same spot (fake bold / shadows)
        let mut k = 1;
        while k < g.len() {
            if g[k].text == g[k - 1].text
                && (g[k].x0 - g[k - 1].x0).abs() < 1.5
                && (g[k].y - g[k - 1].y).abs() < 1.0
            {
                g.remove(k);
            } else {
                k += 1;
            }
        }
        let mut segs: Vec<Seg> = Vec::new();
        let mut text = String::new();
        let mut tabs: Vec<f64> = Vec::new();
        let mut lead: Option<f64> = None;
        let mut prev: Option<f64> = None;
        let mut leader_pending = false;
        let mut rtab_on = false;
        let (mut best_n, mut size) = (0usize, g[0].size);
        let (mut bold_n, mut all_n) = (0usize, 0usize);
        let y = g[0].y;
        let mut x0 = f64::MAX;
        let mut force_space = false;
        for r in &g {
            if r.text.trim().is_empty() {
                if prev.is_some() {
                    force_space = true;
                }
                continue;
            }
            if x0 == f64::MAX {
                x0 = r.x0;
            }
            if is_leader_text(&r.text) {
                leader_pending = true;
                continue;
            }
            let n = r.text.chars().filter(|c| !c.is_whitespace()).count();
            all_n += n;
            if r.bold {
                bold_n += n;
            }
            if n > best_n {
                best_n = n;
                size = r.size;
            }
            if let Some(px) = prev {
                let gap = r.x0 - px;
                if leader_pending {
                    push_seg(&mut segs, &mut text, "\t", r);
                    rtab_on = true;
                    leader_pending = false;
                } else if lead.is_none()
                    && tabs.is_empty()
                    && is_marker(&text)
                    && gap > 0.45 * r.size
                {
                    push_seg(&mut segs, &mut text, "\t", r);
                    lead = Some(r.x0);
                } else if gap > 3.0 * r.size {
                    push_seg(&mut segs, &mut text, "\t", r);
                    tabs.push(r.x0);
                } else if (gap > 0.15 * r.size || (force_space && gap > 0.02 * r.size))
                    && !text.ends_with(' ')
                    && !r.text.starts_with(' ')
                {
                    push_seg(&mut segs, &mut text, " ", r);
                }
                force_space = false;
            }
            push_seg(&mut segs, &mut text, &r.text, r);
            prev = Some(match prev {
                Some(p) => p.max(r.x1),
                None => r.x1,
            });
        }
        // trim trailing spaces
        while let Some(l) = segs.last_mut() {
            let t = l.text.trim_end().to_string();
            if t.is_empty() {
                segs.pop();
            } else {
                l.text = t;
                break;
            }
        }
        let t = text.trim_end().to_string();
        if t.trim().is_empty() || x0 == f64::MAX {
            continue;
        }
        out.push(Line {
            page,
            y,
            x0,
            x1: prev.unwrap_or(x0),
            size,
            bold: all_n > 0 && bold_n * 2 > all_n,
            segs,
            text: t,
            tabs,
            lead,
            rtab: if rtab_on { prev } else { None },
        });
    }
    out
}

#[derive(Clone)]
struct Para {
    page: usize,
    segs: Vec<Seg>,
    text: String,
    x0: f64,
    cx: f64,
    size: f64,
    bold: bool,
    align: u8, // 0 left, 1 centre, 2 right, 3 justified
    tabs: Vec<f64>,
    lead: bool,
    rtab: Option<f64>,
    nlines: usize,
    first_y: f64,
    last_y: f64,
    last_x0: f64,
    last_x1: f64,
    full: usize,
    pitch1: f64,
}

fn starts_item(t: &str) -> bool {
    let mut ch = t.chars();
    let c = match ch.next() {
        Some(c) => c,
        None => return false,
    };
    if "•●▪◦■□▸►‣➢".contains(c) {
        return true;
    }
    if "-–—*".contains(c) {
        return matches!(ch.next(), Some(' ') | Some('\t'));
    }
    if c.is_ascii_digit() {
        let mut n = 1;
        loop {
            match ch.next() {
                Some(d) if d.is_ascii_digit() && n < 3 => n += 1,
                Some('.') | Some(')') => return matches!(ch.next(), Some(' ') | Some('\t')),
                _ => return false,
            }
        }
    }
    false
}

fn make_paras(lines: Vec<Line>, l: f64, r: f64, page_c: f64, w: f64) -> Vec<Para> {
    let mut paras: Vec<Para> = Vec::new();
    for ln in lines {
        let cx = (ln.x0 + ln.x1) / 2.0;
        let plain = ln.tabs.is_empty() && ln.lead.is_none() && ln.rtab.is_none();
        let align: u8 = if plain
            && (cx - page_c).abs() < 0.02 * w
            && (ln.x0 - l) > 0.04 * w
            && (r - ln.x1) > 0.04 * w
        {
            1
        } else if plain && (r - ln.x1).abs() < 0.01 * w && (ln.x0 - l) > 0.35 * w {
            2
        } else {
            0
        };
        let merge = match paras.last() {
            Some(p) => {
                let big = p.size.max(ln.size);
                let drop = p.last_y - ln.y;
                let est = if p.nlines > 1 {
                    (p.first_y - p.last_y) / (p.nlines as f64 - 1.0)
                } else {
                    0.0
                };
                let pitch_ok = drop > 0.2 * big
                    && if est > 0.0 {
                        (drop - est).abs() <= 0.15 * est + 0.6
                    } else {
                        drop <= 2.05 * big
                    };
                let wrapped = p.last_x1 >= r - 0.25 * (r - l);
                p.page == ln.page
                    && p.rtab.is_none()
                    && p.tabs.is_empty()
                    && ln.tabs.is_empty()
                    && ln.lead.is_none()
                    && p.align == 0
                    && align == 0
                    && p.bold == ln.bold
                    && (p.size - ln.size).abs() <= 0.12 * big
                    && pitch_ok
                    && !starts_item(&ln.text)
                    && wrapped
                    && ((ln.x0 - p.last_x0).abs() <= 1.5 * big
                        || (p.nlines == 1 && (ln.x0 - p.x0).abs() <= 4.5 * big))
            }
            None => false,
        };
        if merge {
            if let Some(p) = paras.last_mut() {
                if p.last_x1 >= r - 0.015 * w {
                    p.full += 1;
                }
                let lower = ln
                    .text
                    .chars()
                    .next()
                    .map(|c| c.is_lowercase())
                    .unwrap_or(false);
                let mut joined_hyphen = false;
                if p.text.ends_with('-') && lower {
                    if let Some(s) = p.segs.last_mut() {
                        if s.text.ends_with('-') {
                            s.text.pop();
                            joined_hyphen = true;
                        }
                    }
                    if joined_hyphen {
                        p.text.pop();
                    }
                }
                let mut it = ln.segs.into_iter();
                if !joined_hyphen {
                    if let Some(s0) = it.next() {
                        // the separating space takes the style of the next piece
                        let mut sp = s0.clone();
                        sp.text = " ".to_string();
                        p.text.push(' ');
                        if let Some(last) = p.segs.last_mut() {
                            if (last.size - sp.size).abs() < 0.3
                                && last.bold == sp.bold
                                && last.italic == sp.italic
                                && last.color == sp.color
                                && last.font == sp.font
                            {
                                last.text.push(' ');
                            } else {
                                p.segs.push(sp);
                            }
                        }
                        p.segs.push(s0);
                    }
                }
                for s in it {
                    p.segs.push(s);
                }
                // fold neighbouring pieces of the same style back together
                let mut folded: Vec<Seg> = Vec::new();
                for s in p.segs.drain(..) {
                    if let Some(last) = folded.last_mut() {
                        if (last.size - s.size).abs() < 0.3
                            && last.bold == s.bold
                            && last.italic == s.italic
                            && last.color == s.color
                            && last.font == s.font
                        {
                            last.text.push_str(&s.text);
                            continue;
                        }
                    }
                    folded.push(s);
                }
                p.segs = folded;
                p.text.push_str(&ln.text);
                if p.nlines == 1 && !p.lead {
                    p.cx = ln.x0;
                }
                p.nlines += 1;
                p.last_y = ln.y;
                p.last_x0 = ln.x0;
                p.last_x1 = ln.x1;
                p.rtab = ln.rtab;
            }
        } else {
            paras.push(Para {
                page: ln.page,
                segs: ln.segs,
                text: ln.text,
                x0: ln.x0,
                cx: ln.lead.unwrap_or(ln.x0),
                size: ln.size,
                bold: ln.bold,
                align,
                tabs: ln.tabs,
                lead: ln.lead.is_some(),
                rtab: ln.rtab,
                nlines: 1,
                first_y: ln.y,
                last_y: ln.y,
                last_x0: ln.x0,
                last_x1: ln.x1,
                full: 0,
                pitch1: ln.size * 1.17,
            });
        }
    }
    for p in paras.iter_mut() {
        if p.align == 0 && p.nlines >= 2 && p.full >= p.nlines - 1 {
            p.align = 3;
        }
    }
    // single lines that sit closer than a normal line height get a tighter line box
    let n = paras.len();
    for i in 0..n {
        if paras[i].nlines != 1 {
            continue;
        }
        let mut d = paras[i].size * 1.17;
        if i > 0 && paras[i - 1].page == paras[i].page {
            d = d.min(paras[i - 1].last_y - paras[i].first_y);
        }
        if i + 1 < n && paras[i + 1].page == paras[i].page {
            d = d.min(paras[i].last_y - paras[i + 1].first_y);
        }
        paras[i].pitch1 = d.max(paras[i].size * 0.95).min(paras[i].size * 1.17);
    }
    paras
}

fn para_pitch(p: &Para) -> f64 {
    if p.nlines > 1 {
        ((p.first_y - p.last_y) / (p.nlines as f64 - 1.0)).max(p.size * 0.95)
    } else {
        p.pitch1
    }
}

fn para_top(p: &Para) -> f64 {
    p.first_y + 0.8 * para_pitch(p)
}

fn para_bot(p: &Para) -> f64 {
    p.last_y - 0.2 * para_pitch(p)
}

// ----- tables drawn with ruling lines -----

struct TCell {
    span: usize,
    vm: u8, // 0 none, 1 start of a vertical merge, 2 continuation
    x0: f64,
    borders: [bool; 4], // top, left, bottom, right
    shade: Option<u32>,
    valign: u8, // 0 top, 1 centre, 2 bottom
    before: f64,
    paras: Vec<Para>,
}

struct TRow {
    h: f64,
    cells: Vec<TCell>,
}

struct Table {
    x0: f64,
    ytop: f64,
    ybot: f64,
    cols: Vec<f64>,
    rows: Vec<TRow>,
}

fn merge_rules(mut v: Vec<(f64, f64, f64)>) -> Vec<(f64, f64, f64)> {
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = Vec::new();
    let mut i = 0;
    while i < v.len() {
        let at0 = v[i].0;
        let mut j = i;
        let mut grp: Vec<(f64, f64, f64)> = Vec::new();
        while j < v.len() && v[j].0 - at0 <= 1.5 {
            grp.push(v[j]);
            j += 1;
        }
        grp.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let at = grp.iter().map(|g| g.0).sum::<f64>() / grp.len() as f64;
        let (mut lo, mut hi) = (grp[0].1, grp[0].2);
        for g in grp.iter().skip(1) {
            if g.1 <= hi + 2.0 {
                hi = hi.max(g.2);
            } else {
                out.push((at, lo, hi));
                lo = g.1;
                hi = g.2;
            }
        }
        out.push((at, lo, hi));
        i = j;
    }
    out
}

fn dedupe_pos(mut v: Vec<f64>, tol: f64) -> Vec<f64> {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<f64> = Vec::new();
    let mut grp: Vec<f64> = Vec::new();
    for x in v {
        if let Some(f) = grp.first() {
            if x - f > tol {
                out.push(grp.iter().sum::<f64>() / grp.len() as f64);
                grp.clear();
            }
        }
        grp.push(x);
    }
    if !grp.is_empty() {
        out.push(grp.iter().sum::<f64>() / grp.len() as f64);
    }
    out
}

fn uf_find(p: &mut Vec<usize>, x: usize) -> usize {
    let mut r = x;
    while p[r] != r {
        r = p[r];
    }
    let mut c = x;
    while p[c] != r {
        let nx = p[c];
        p[c] = r;
        c = nx;
    }
    r
}

struct GCell {
    r: usize,
    c: usize,
    r2: usize,
    c2: usize,
}

fn find_tables(rules: &[Rule], fills: &[Fill], runs: &mut Vec<Run>, page: usize) -> Vec<Table> {
    let hs = merge_rules(
        rules
            .iter()
            .filter(|r| r.horiz)
            .map(|r| (r.at, r.lo, r.hi))
            .collect(),
    );
    let vs = merge_rules(
        rules
            .iter()
            .filter(|r| !r.horiz)
            .map(|r| (r.at, r.lo, r.hi))
            .collect(),
    );
    let nh = hs.len();
    if nh < 2 || vs.len() < 2 || nh + vs.len() > 4000 {
        return Vec::new();
    }
    let mut parent: Vec<usize> = (0..nh + vs.len()).collect();
    for (i, h) in hs.iter().enumerate() {
        for (j, v) in vs.iter().enumerate() {
            if v.0 >= h.1 - 2.5 && v.0 <= h.2 + 2.5 && h.0 >= v.1 - 2.5 && h.0 <= v.2 + 2.5 {
                let (a, b) = (uf_find(&mut parent, i), uf_find(&mut parent, nh + j));
                if a != b {
                    parent[a] = b;
                }
            }
        }
    }
    let mut clusters: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..nh + vs.len() {
        let r = uf_find(&mut parent, i);
        clusters.entry(r).or_default().push(i);
    }
    let mut keys: Vec<usize> = clusters.keys().copied().collect();
    keys.sort();
    let mut tables: Vec<Table> = Vec::new();
    for key in keys {
        let idx = &clusters[&key];
        let hh: Vec<(f64, f64, f64)> = idx.iter().filter(|&&i| i < nh).map(|&i| hs[i]).collect();
        let vv: Vec<(f64, f64, f64)> = idx
            .iter()
            .filter(|&&i| i >= nh)
            .map(|&i| vs[i - nh])
            .collect();
        if hh.len() < 2 || vv.len() < 2 {
            continue;
        }
        let xs = dedupe_pos(vv.iter().map(|v| v.0).collect(), 3.0);
        let mut ys = dedupe_pos(hh.iter().map(|h| h.0).collect(), 3.0);
        ys.reverse(); // top to bottom
        if xs.len() < 2 || ys.len() < 2 {
            continue;
        }
        let (ncols, nrows) = (xs.len() - 1, ys.len() - 1);
        if ncols * nrows > 900 {
            continue;
        }
        if (0..ncols).any(|c| xs[c + 1] - xs[c] < 6.0)
            || (0..nrows).any(|r| ys[r] - ys[r + 1] < 5.0)
        {
            continue;
        }
        let hcov = |y: f64, xa: f64, xb: f64| -> f64 {
            let mut t = 0.0;
            for h in hh.iter().filter(|h| (h.0 - y).abs() <= 2.5) {
                t += (h.2.min(xb) - h.1.max(xa)).max(0.0);
            }
            (t / (xb - xa).max(0.1)).min(1.0)
        };
        let vcov = |x: f64, ya: f64, yb: f64| -> f64 {
            let mut t = 0.0;
            for v in vv.iter().filter(|v| (v.0 - x).abs() <= 2.5) {
                t += (v.2.min(yb) - v.1.max(ya)).max(0.0);
            }
            (t / (yb - ya).max(0.1)).min(1.0)
        };
        // cells, merging where the line between two cells is missing
        let mut covered = vec![vec![false; ncols]; nrows];
        let mut owner = vec![vec![0usize; ncols]; nrows];
        let mut gcs: Vec<GCell> = Vec::new();
        for r in 0..nrows {
            for c in 0..ncols {
                if covered[r][c] {
                    continue;
                }
                let mut c2 = c;
                while c2 + 1 < ncols
                    && !covered[r][c2 + 1]
                    && vcov(xs[c2 + 1], ys[r + 1], ys[r]) < 0.5
                {
                    c2 += 1;
                }
                let mut r2 = r;
                while r2 + 1 < nrows
                    && (c..=c2).all(|cc| {
                        !covered[r2 + 1][cc] && hcov(ys[r2 + 1], xs[cc], xs[cc + 1]) < 0.5
                    })
                {
                    r2 += 1;
                }
                let gi = gcs.len();
                for rr in r..=r2 {
                    for cc in c..=c2 {
                        covered[rr][cc] = true;
                        owner[rr][cc] = gi;
                    }
                }
                gcs.push(GCell { r, c, r2, c2 });
            }
        }
        // text into cells
        let (bx0, bx1, by0, by1) = (xs[0] - 1.0, xs[ncols] + 1.0, ys[nrows] - 1.0, ys[0] + 1.0);
        let mut cell_runs: Vec<Vec<Run>> = (0..gcs.len()).map(|_| Vec::new()).collect();
        let mut rest: Vec<Run> = Vec::new();
        for run in std::mem::take(runs) {
            let px = run.x0 + 0.5;
            let py = run.y + 0.2 * run.size;
            if px >= bx0 && px <= bx1 && py >= by0 && py <= by1 {
                let c = (0..ncols).find(|&c| px >= xs[c] - 0.5 && px < xs[c + 1]);
                let r = (0..nrows).find(|&r| py >= ys[r + 1] && py < ys[r] + 0.5);
                if let (Some(c), Some(r)) = (c, r) {
                    cell_runs[owner[r][c]].push(run);
                    continue;
                }
            }
            rest.push(run);
        }
        *runs = rest;
        let mut cell_paras: Vec<Vec<Para>> = Vec::new();
        let mut cell_meta: Vec<(Option<u32>, u8, f64)> = Vec::new();
        for (gi, g) in gcs.iter().enumerate() {
            let (cx0, cx1) = (xs[g.c], xs[g.c2 + 1]);
            let (ct, cb) = (ys[g.r], ys[g.r2 + 1]);
            let lines = build_lines(std::mem::take(&mut cell_runs[gi]), page);
            let paras = make_paras(lines, cx0 + 2.0, cx1 - 2.0, (cx0 + cx1) / 2.0, cx1 - cx0);
            let mut shade = None;
            let carea = ((cx1 - cx0) * (ct - cb)).max(1.0);
            for f in fills.iter().rev() {
                let ow = (f.x1.min(cx1) - f.x0.max(cx0)).max(0.0);
                let oh = (f.y1.min(ct) - f.y0.max(cb)).max(0.0);
                if ow * oh / carea >= 0.6 {
                    shade = Some(f.color);
                    break;
                }
            }
            let (mut valign, mut before) = (0u8, 0.0);
            if let (Some(first), Some(last)) = (paras.first(), paras.last()) {
                let tg = ct - para_top(first);
                let bg = para_bot(last) - cb;
                if tg > 2.0 && (tg - bg).abs() <= (0.3 * (tg + bg)).max(2.0) {
                    valign = 1;
                } else if tg > 4.0 && bg < tg * 0.4 {
                    valign = 2;
                } else {
                    before = tg.max(0.0);
                }
            }
            cell_paras.push(paras);
            cell_meta.push((shade, valign, before));
        }
        let mut rows: Vec<TRow> = Vec::new();
        for r in 0..nrows {
            let mut cells: Vec<TCell> = Vec::new();
            let mut c = 0;
            while c < ncols {
                let gi = owner[r][c];
                let g = &gcs[gi];
                let (x0, x1) = (xs[g.c], xs[g.c2 + 1]);
                let left = vcov(x0, ys[g.r2 + 1], ys[g.r]) >= 0.5;
                let right = vcov(x1, ys[g.r2 + 1], ys[g.r]) >= 0.5;
                let top = hcov(ys[g.r], x0, x1) >= 0.5;
                let bottom = hcov(ys[g.r2 + 1], x0, x1) >= 0.5;
                let (shade, valign, before) = cell_meta[gi];
                if g.r == r {
                    cells.push(TCell {
                        span: g.c2 - g.c + 1,
                        vm: if g.r2 > g.r { 1 } else { 0 },
                        x0,
                        borders: [top, left, bottom, right],
                        shade,
                        valign,
                        before,
                        paras: std::mem::take(&mut cell_paras[gi]),
                    });
                } else {
                    cells.push(TCell {
                        span: g.c2 - g.c + 1,
                        vm: 2,
                        x0,
                        borders: [false, left, bottom && r == g.r2, right],
                        shade,
                        valign: 0,
                        before: 0.0,
                        paras: Vec::new(),
                    });
                }
                c = g.c2 + 1;
            }
            rows.push(TRow {
                h: ys[r] - ys[r + 1],
                cells,
            });
        }
        tables.push(Table {
            x0: xs[0],
            ytop: ys[0],
            ybot: ys[nrows],
            cols: (0..ncols).map(|c| xs[c + 1] - xs[c]).collect(),
            rows,
        });
    }
    tables
}

// ----- writing the Word file -----

fn tw(pt: f64) -> i64 {
    (pt * 20.0).round() as i64
}

fn seg_xml(sg: &Seg) -> String {
    let sz = ((sg.size * 2.0).round() as i64).max(8).min(200);
    let f = xml_escape(&sg.font);
    let mut o = format!(
        "<w:r><w:rPr><w:rFonts w:ascii=\"{f}\" w:hAnsi=\"{f}\" w:cs=\"{f}\" w:eastAsia=\"{f}\"/>"
    );
    if sg.bold {
        o.push_str("<w:b/><w:bCs/>");
    }
    if sg.italic {
        o.push_str("<w:i/><w:iCs/>");
    }
    if sg.color != 0 {
        o.push_str(&format!("<w:color w:val=\"{:06X}\"/>", sg.color));
    }
    o.push_str(&format!(
        "<w:sz w:val=\"{sz}\"/><w:szCs w:val=\"{sz}\"/></w:rPr>"
    ));
    let mut first = true;
    for part in sg.text.split('\t') {
        if !first {
            o.push_str("<w:tab/>");
        }
        first = false;
        if !part.is_empty() {
            o.push_str(&format!(
                "<w:t xml:space=\"preserve\">{}</w:t>",
                xml_escape(part)
            ));
        }
    }
    o.push_str("</w:r>");
    o
}

fn para_xml(p: &Para, lref: f64, before: f64, after: f64, brk: bool) -> String {
    let mut ppr = String::from("<w:pPr>");
    if brk {
        ppr.push_str("<w:pageBreakBefore/>");
    }
    if !p.tabs.is_empty() || p.rtab.is_some() {
        ppr.push_str("<w:tabs>");
        for x in &p.tabs {
            let pos = tw(x - lref).max(1);
            ppr.push_str(&format!("<w:tab w:val=\"left\" w:pos=\"{pos}\"/>"));
        }
        if let Some(x) = p.rtab {
            let pos = tw(x - lref).max(1);
            ppr.push_str(&format!(
                "<w:tab w:val=\"right\" w:leader=\"dot\" w:pos=\"{pos}\"/>"
            ));
        }
        ppr.push_str("</w:tabs>");
    }
    let pitch = para_pitch(p);
    let rule = if pitch >= p.size * 0.95 {
        "exact"
    } else {
        "atLeast"
    };
    ppr.push_str(&format!(
        "<w:spacing w:before=\"{}\" w:after=\"{}\" w:line=\"{}\" w:lineRule=\"{}\"/>",
        tw(before).max(0).min(31000),
        tw(after).max(0).min(31000),
        tw(pitch),
        rule
    ));
    if p.align == 0 || p.align == 3 {
        let left_pt = if p.lead || p.nlines > 1 { p.cx } else { p.x0 };
        let left = tw(left_pt - lref).max(0).min(9000);
        let first = tw(p.x0 - left_pt);
        let mut ind = String::new();
        if left >= 1 {
            ind.push_str(&format!(" w:left=\"{left}\""));
        }
        if first >= 20 {
            ind.push_str(&format!(" w:firstLine=\"{first}\""));
        } else if first <= -20 {
            ind.push_str(&format!(
                " w:hanging=\"{}\"",
                (-first).min(left.max(0).max(1))
            ));
        }
        if !ind.is_empty() {
            ppr.push_str(&format!("<w:ind{ind}/>"));
        }
        if p.align == 3 {
            ppr.push_str("<w:jc w:val=\"both\"/>");
        }
    } else if p.align == 1 {
        ppr.push_str("<w:jc w:val=\"center\"/>");
    } else {
        ppr.push_str("<w:jc w:val=\"right\"/>");
    }
    ppr.push_str("</w:pPr>");
    let mut runs = String::new();
    for s in &p.segs {
        runs.push_str(&seg_xml(s));
    }
    format!("<w:p>{ppr}{runs}</w:p>")
}

fn top_spacer_xml(h: f64, brk: bool) -> String {
    format!(
        "<w:p><w:pPr>{}<w:spacing w:before=\"0\" w:after=\"0\" w:line=\"{}\" w:lineRule=\"exact\"/><w:rPr><w:sz w:val=\"2\"/></w:rPr></w:pPr></w:p>",
        if brk { "<w:pageBreakBefore/>" } else { "" },
        tw(h).max(20).min(31000)
    )
}

fn spacer_xml(before: f64, after: f64, brk: bool, sect: Option<&str>) -> String {
    format!(
        "<w:p><w:pPr>{}<w:spacing w:before=\"{}\" w:after=\"{}\" w:line=\"20\" w:lineRule=\"exact\"/><w:rPr><w:sz w:val=\"2\"/></w:rPr>{}</w:pPr></w:p>",
        if brk { "<w:pageBreakBefore/>" } else { "" },
        tw(before).max(0).min(31000),
        tw(after).max(0).min(31000),
        sect.unwrap_or("")
    )
}

fn border_xml(name: &str, on: bool) -> String {
    if on {
        format!("<w:{name} w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"000000\"/>")
    } else {
        format!("<w:{name} w:val=\"nil\"/>")
    }
}

fn table_xml(t: &Table, lref: f64) -> String {
    let total: i64 = t.cols.iter().map(|c| tw(*c)).sum();
    let mut o = format!(
        "<w:tbl><w:tblPr><w:tblW w:w=\"{total}\" w:type=\"dxa\"/><w:tblInd w:w=\"{}\" w:type=\"dxa\"/><w:tblLayout w:type=\"fixed\"/><w:tblCellMar><w:top w:w=\"0\" w:type=\"dxa\"/><w:left w:w=\"40\" w:type=\"dxa\"/><w:bottom w:w=\"0\" w:type=\"dxa\"/><w:right w:w=\"40\" w:type=\"dxa\"/></w:tblCellMar></w:tblPr><w:tblGrid>",
        tw(t.x0 - lref)
    );
    for c in &t.cols {
        o.push_str(&format!("<w:gridCol w:w=\"{}\"/>", tw(*c)));
    }
    o.push_str("</w:tblGrid>");
    let mut ci = 0usize; // first grid column of the current cell
    for row in &t.rows {
        o.push_str(&format!(
            "<w:tr><w:trPr><w:cantSplit/><w:trHeight w:val=\"{}\" w:hRule=\"atLeast\"/></w:trPr>",
            tw(row.h).max(20)
        ));
        ci = 0;
        for cell in &row.cells {
            let w: i64 = t.cols[ci..(ci + cell.span).min(t.cols.len())]
                .iter()
                .map(|c| tw(*c))
                .sum();
            ci += cell.span;
            o.push_str(&format!(
                "<w:tc><w:tcPr><w:tcW w:w=\"{w}\" w:type=\"dxa\"/>"
            ));
            if cell.span > 1 {
                o.push_str(&format!("<w:gridSpan w:val=\"{}\"/>", cell.span));
            }
            match cell.vm {
                1 => o.push_str("<w:vMerge w:val=\"restart\"/>"),
                2 => o.push_str("<w:vMerge/>"),
                _ => {}
            }
            o.push_str("<w:tcBorders>");
            o.push_str(&border_xml("top", cell.borders[0]));
            o.push_str(&border_xml("left", cell.borders[1]));
            o.push_str(&border_xml("bottom", cell.borders[2]));
            o.push_str(&border_xml("right", cell.borders[3]));
            o.push_str("</w:tcBorders>");
            if let Some(c) = cell.shade {
                o.push_str(&format!(
                    "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"{:06X}\"/>",
                    c
                ));
            }
            match cell.valign {
                1 => o.push_str("<w:vAlign w:val=\"center\"/>"),
                2 => o.push_str("<w:vAlign w:val=\"bottom\"/>"),
                _ => {}
            }
            o.push_str("</w:tcPr>");
            if cell.paras.is_empty() {
                o.push_str(&spacer_xml(0.0, 0.0, false, None));
            } else {
                let n = cell.paras.len();
                for (k, p) in cell.paras.iter().enumerate() {
                    let before = if k == 0 { cell.before } else { 0.0 };
                    let after = if k + 1 < n {
                        (para_bot(p) - para_top(&cell.paras[k + 1])).max(0.0)
                    } else {
                        0.0
                    };
                    o.push_str(&para_xml(p, cell.x0 + 2.0, before, after, false));
                }
            }
            o.push_str("</w:tc>");
        }
        o.push_str("</w:tr>");
    }
    let _ = ci;
    o.push_str("</w:tbl>");
    o
}

fn drawing_xml(rid: &str, key: usize, w_pt: f64, h_pt: f64, id: u32) -> String {
    let (cx, cy) = (
        (w_pt * 12700.0).round() as i64,
        (h_pt * 12700.0).round() as i64,
    );
    format!(
        "<w:r><w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{cx}\" cy=\"{cy}\"/><wp:docPr id=\"{id}\" name=\"Picture {id}\"/><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic><pic:nvPicPr><pic:cNvPr id=\"{id}\" name=\"image{key}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>"
    )
}

fn imgs_xml(
    row: &[Img],
    lref: f64,
    page_c: f64,
    pw: f64,
    before: f64,
    after: f64,
    brk: bool,
    did: &mut u32,
) -> String {
    let mut ppr = String::from("<w:pPr>");
    if brk {
        ppr.push_str("<w:pageBreakBefore/>");
    }
    let x0 = row.iter().map(|i| i.x0).fold(f64::MAX, f64::min);
    let x1 = row.iter().map(|i| i.x1).fold(f64::MIN, f64::max);
    let centered = row.len() == 1 && ((x0 + x1) / 2.0 - page_c).abs() < 0.03 * pw;
    if row.len() > 1 {
        ppr.push_str("<w:tabs>");
        for i in row.iter().skip(1) {
            ppr.push_str(&format!(
                "<w:tab w:val=\"left\" w:pos=\"{}\"/>",
                tw(i.x0 - lref).max(1)
            ));
        }
        ppr.push_str("</w:tabs>");
    }
    ppr.push_str(&format!(
        "<w:spacing w:before=\"{}\" w:after=\"{}\" w:line=\"240\" w:lineRule=\"auto\"/>",
        tw(before).max(0).min(31000),
        tw(after).max(0).min(31000)
    ));
    if centered {
        ppr.push_str("<w:jc w:val=\"center\"/>");
    } else {
        let left = tw(x0 - lref).max(0).min(9000);
        if left > 0 {
            ppr.push_str(&format!("<w:ind w:left=\"{left}\"/>"));
        }
    }
    ppr.push_str("<w:rPr><w:sz w:val=\"2\"/></w:rPr></w:pPr>");
    let mut runs = String::new();
    for (k, i) in row.iter().enumerate() {
        if k > 0 {
            runs.push_str("<w:r><w:rPr><w:sz w:val=\"2\"/></w:rPr><w:tab/></w:r>");
        }
        *did += 1;
        runs.push_str(&drawing_xml(
            &format!("rId{}", 100 + i.key),
            i.key,
            i.x1 - i.x0,
            i.y1 - i.y0,
            *did,
        ));
    }
    format!("<w:p>{ppr}{runs}</w:p>")
}

enum BKind {
    Para(Para),
    Imgs(Vec<Img>),
    Table(Table),
}

struct Block {
    top: f64,
    bottom: f64,
    kind: BKind,
}

struct PageRaw {
    b: (f64, f64, f64, f64),
    lines: Vec<Line>,
    tables: Vec<Table>,
    imgs: Vec<Img>,
}

fn group_imgs(mut imgs: Vec<Img>) -> Vec<Vec<Img>> {
    imgs.sort_by(|a, b| b.y1.partial_cmp(&a.y1).unwrap_or(std::cmp::Ordering::Equal));
    let mut rows: Vec<Vec<Img>> = Vec::new();
    for i in imgs {
        let mut placed = false;
        if let Some(row) = rows.last_mut() {
            let top = row.iter().map(|r| r.y1).fold(f64::MIN, f64::max);
            let bot = row.iter().map(|r| r.y0).fold(f64::MAX, f64::min);
            let ov = (top.min(i.y1) - bot.max(i.y0)).max(0.0);
            let small = (top - bot).min(i.y1 - i.y0).max(1.0);
            if ov / small > 0.5 {
                row.push(i.clone());
                placed = true;
            }
        }
        if !placed {
            rows.push(vec![i]);
        }
    }
    for r in rows.iter_mut() {
        r.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal));
    }
    rows
}

fn pct(v: &mut Vec<f64>, q: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let i = ((v.len() as f64 - 1.0) * q).round() as usize;
    v[i.min(v.len() - 1)]
}

/// Built-in conversion: text with its fonts and styles, pictures, ruled tables,
/// bullets, centred and justified paragraphs and page breaks.
fn basic_docx(path: &str) -> Result<Vec<u8>, String> {
    let doc = Document::load(path).map_err(|e| e.to_string())?;
    if doc.trailer.has(b"Encrypt") {
        return Err("This PDF is password-protected. Remove the password first.".into());
    }
    let pages: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    let mut store = Store::default();
    let mut raws: Vec<PageRaw> = Vec::new();
    let mut skipped = 0usize;
    for (pi, pid) in pages.iter().enumerate() {
        let b = page_box(&doc, *pid);
        let mut pd = page_data(&doc, &mut store, *pid);
        skipped += pd.skipped;
        let area = ((b.2 - b.0) * (b.3 - b.1)).max(1.0);
        if pd.runs.len() >= 5 {
            // a full-page picture behind real text is a background or a scan with a text layer
            pd.imgs
                .retain(|i| (i.x1 - i.x0) * (i.y1 - i.y0) < 0.8 * area);
        }
        for r in pd.runs.iter_mut() {
            r.invisible = false;
        }
        let tables = find_tables(&pd.rules, &pd.fills, &mut pd.runs, pi);
        let lines = build_lines(pd.runs, pi);
        // pictures lying on top of a table (stamps, seals) would only push the page over
        let mut imgs = pd.imgs;
        imgs.retain(|i| {
            let (cx, cy) = ((i.x0 + i.x1) / 2.0, (i.y0 + i.y1) / 2.0);
            !tables.iter().any(|t| {
                let w: f64 = t.cols.iter().sum();
                cx >= t.x0 && cx <= t.x0 + w && cy >= t.ybot && cy <= t.ytop
            })
        });
        raws.push(PageRaw {
            b,
            lines,
            tables,
            imgs,
        });
    }
    let nothing = raws
        .iter()
        .all(|r| r.lines.is_empty() && r.tables.is_empty() && r.imgs.is_empty());
    if nothing {
        return Err(if skipped > 0 {
            format!(
                "the text uses fonts it cannot read ({} pages, {} unreadable text pieces).",
                pages.len(),
                skipped
            )
        } else {
            format!("no text or pictures were found ({} pages).", pages.len())
        });
    }
    // text area: robust left / right edges of the body text
    let mut xs0: Vec<f64> = Vec::new();
    let mut xs1: Vec<f64> = Vec::new();
    for r in &raws {
        for l in &r.lines {
            if l.text.chars().count() >= 25 {
                xs0.push(l.x0);
                xs1.push(l.x1);
            }
        }
    }
    let first_box = raws
        .first()
        .map(|r| r.b)
        .unwrap_or((0.0, 0.0, 595.0, 842.0));
    let (l, r) = if xs0.len() >= 3 {
        (pct(&mut xs0, 0.03), pct(&mut xs1, 0.97))
    } else {
        let mut a: Vec<f64> = raws
            .iter()
            .flat_map(|p| p.lines.iter().map(|l| l.x0))
            .collect();
        let mut c: Vec<f64> = raws
            .iter()
            .flat_map(|p| p.lines.iter().map(|l| l.x1))
            .collect();
        if a.is_empty() {
            (first_box.0 + 36.0, first_box.2 - 36.0)
        } else {
            (pct(&mut a, 0.0), pct(&mut c, 1.0))
        }
    };
    let ml = (l - first_box.0).max(18.0).min(250.0);
    let mr = (first_box.2 - r - 1.5).max(0.0).min(250.0);
    // blocks of every page
    let mut pages_blocks: Vec<(Vec<Block>, (f64, f64, f64, f64))> = Vec::new();
    for raw in raws {
        let (bx0, _by0, bx1, _by1) = raw.b;
        let (pw, pc) = (bx1 - bx0, (bx0 + bx1) / 2.0);
        let mut blocks: Vec<Block> = Vec::new();
        for p in make_paras(raw.lines, l, r, pc, pw) {
            blocks.push(Block {
                top: para_top(&p),
                bottom: para_bot(&p),
                kind: BKind::Para(p),
            });
        }
        for row in group_imgs(raw.imgs) {
            let top = row.iter().map(|i| i.y1).fold(f64::MIN, f64::max);
            let bot = row.iter().map(|i| i.y0).fold(f64::MAX, f64::min);
            blocks.push(Block {
                top,
                bottom: bot,
                kind: BKind::Imgs(row),
            });
        }
        for t in raw.tables {
            blocks.push(Block {
                top: t.ytop,
                bottom: t.ybot,
                kind: BKind::Table(t),
            });
        }
        blocks.sort_by(|a, b| {
            b.top
                .partial_cmp(&a.top)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        pages_blocks.push((blocks, raw.b));
    }
    // page margins from the real positions
    let mut tm = f64::MAX;
    let mut bm = f64::MAX;
    for (blocks, b) in &pages_blocks {
        if let Some(f) = blocks.first() {
            tm = tm.min(b.3 - f.top);
        }
        let low = blocks.iter().map(|x| x.bottom).fold(f64::MAX, f64::min);
        if low < f64::MAX {
            bm = bm.min(low - b.1);
        }
    }
    let tm = if tm == f64::MAX {
        36.0
    } else {
        tm.max(0.0).min(150.0)
    };
    let bm = if bm == f64::MAX {
        18.0
    } else {
        (bm - 8.0).max(0.0).min(72.0)
    };
    let sect = |b: &(f64, f64, f64, f64)| -> String {
        format!(
            "<w:sectPr><w:pgSz w:w=\"{}\" w:h=\"{}\"/><w:pgMar w:top=\"{}\" w:right=\"{}\" w:bottom=\"{}\" w:left=\"{}\" w:header=\"0\" w:footer=\"0\" w:gutter=\"0\"/></w:sectPr>",
            tw(((b.2 - b.0).max(100.0)).min(1584.0)),
            tw(((b.3 - b.1).max(100.0)).min(1584.0)),
            tw(tm),
            tw(mr),
            tw(bm),
            tw(ml)
        )
    };
    let size_key =
        |b: &(f64, f64, f64, f64)| ((b.2 - b.0).round() as i64, (b.3 - b.1).round() as i64);
    let mut body = String::new();
    let mut did = 0u32;
    let np = pages_blocks.len();
    for pi in 0..np {
        let (blocks, b) = &pages_blocks[pi];
        let new_group = pi > 0 && size_key(&pages_blocks[pi - 1].1) != size_key(b);
        if new_group {
            // close the previous size group
            body.push_str(&spacer_xml(
                0.0,
                0.0,
                false,
                Some(&sect(&pages_blocks[pi - 1].1)),
            ));
        }
        let brk_first = pi > 0 && !new_group;
        let lref = b.0 + ml;
        let pc = (b.0 + b.2) / 2.0;
        let pw = b.2 - b.0;
        let n = blocks.len();
        if n == 0 {
            body.push_str(&spacer_xml(0.0, 0.0, brk_first, None));
            continue;
        }
        let gap_before = |i: usize| -> f64 {
            if i == 0 {
                (b.3 - tm - blocks[0].top).max(0.0)
            } else {
                (blocks[i - 1].bottom - blocks[i].top).max(0.0)
            }
        };
        let first_gap = gap_before(0);
        let mut brk_pending = brk_first;
        if first_gap >= 1.5 || matches!(blocks[0].kind, BKind::Table(_)) {
            body.push_str(&top_spacer_xml(first_gap.max(1.0), brk_pending));
            brk_pending = false;
        }
        for i in 0..n {
            let prev_table = i > 0 && matches!(blocks[i - 1].kind, BKind::Table(_));
            let before = if i > 0 && prev_table {
                gap_before(i)
            } else {
                0.0
            };
            let after = if i + 1 < n { gap_before(i + 1) } else { 0.0 };
            let brk = i == 0 && brk_pending;
            match &blocks[i].kind {
                BKind::Para(p) => body.push_str(&para_xml(p, lref, before, after, brk)),
                BKind::Imgs(row) => {
                    body.push_str(&imgs_xml(row, lref, pc, pw, before, after, brk, &mut did))
                }
                BKind::Table(t) => {
                    if i > 0 && prev_table {
                        body.push_str(&spacer_xml(
                            0.0,
                            (gap_before(i) - 1.0).max(0.0),
                            false,
                            None,
                        ));
                    }
                    body.push_str(&table_xml(t, lref));
                    if i + 1 == n {
                        // Word needs a paragraph after a table that ends a page
                        body.push_str(&spacer_xml(0.0, 0.0, false, None));
                    }
                }
            }
        }
    }
    body.push_str(&spacer_xml(0.0, 0.0, false, None));
    let last_box = pages_blocks.last().map(|p| p.1).unwrap_or(first_box);
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><w:body>{body}{}</w:body></w:document>",
        sect(&last_box)
    );
    let content_types = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Default Extension=\"png\" ContentType=\"image/png\"/>\
<Default Extension=\"jpeg\" ContentType=\"image/jpeg\"/>\
<Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
<Override PartName=\"/word/settings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml\"/></Types>";
    let rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>";
    let settings = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:settings xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:compat><w:compatSetting w:name=\"compatibilityMode\" w:uri=\"http://schemas.microsoft.com/office/word\" w:val=\"15\"/></w:compat></w:settings>";
    let mut drels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/settings\" Target=\"settings.xml\"/>",
    );
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (
            "[Content_Types].xml".into(),
            content_types.as_bytes().to_vec(),
        ),
        ("_rels/.rels".into(), rels.as_bytes().to_vec()),
        ("word/document.xml".into(), document.into_bytes()),
        ("word/settings.xml".into(), settings.as_bytes().to_vec()),
    ];
    for (i, m) in store.media.iter().enumerate() {
        drels.push_str(&format!(
            "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image\" Target=\"media/image{}.{}\"/>",
            100 + i,
            i,
            m.ext
        ));
        files.push((format!("word/media/image{}.{}", i, m.ext), m.bytes.clone()));
    }
    drels.push_str("</Relationships>");
    files.push(("word/_rels/document.xml.rels".into(), drels.into_bytes()));
    let entries: Vec<(&str, Vec<u8>)> =
        files.iter().map(|(n, d)| (n.as_str(), d.clone())).collect();
    Ok(zip_store(&entries))
}

fn pdf_to_word_one(
    path: &str,
    method: &str,
    f: &Found,
    work: &Path,
) -> Result<(PathBuf, String), String> {
    let order: Vec<&str> = match method {
        "word" => vec!["word"],
        "libreoffice" => vec!["lo"],
        "basic" => vec!["basic"],
        _ => vec!["word", "basic", "lo"],
    };
    let explicit = order.len() == 1;
    let mut errs: Vec<String> = Vec::new();
    for m in order {
        match m {
            "word" => {
                if !(cfg!(windows) && f.word) {
                    if explicit {
                        return Err("Microsoft Word is not installed on this computer.".into());
                    }
                    continue;
                }
                match word_compatible_input(path, work) {
                    Ok((word_input, scaled_pages)) => {
                        let out = work.join("word.docx");
                        match com_convert(PS_WORD_DOCX, &word_input, &out, 300) {
                            Ok(()) => {
                                let engine = if scaled_pages > 0 {
                                    format!(
                                        "Microsoft Word (scaled {scaled_pages} oversized page{})",
                                        if scaled_pages == 1 { "" } else { "s" }
                                    )
                                } else {
                                    "Microsoft Word".into()
                                };
                                return Ok((out, engine));
                            }
                            Err(e) => errs.push(format!("Microsoft Word: {e}")),
                        }
                    }
                    Err(e) => errs.push(format!("Microsoft Word: {e}")),
                }
            }
            "lo" => {
                let Some(lo) = &f.lo else {
                    if explicit {
                        return Err("LibreOffice is not installed on this computer.".into());
                    }
                    continue;
                };
                match lo_convert(
                    lo,
                    Path::new(path),
                    work,
                    "docx:MS Word 2007 XML",
                    Some("writer_pdf_import"),
                ) {
                    Ok(p) => return Ok((p, "LibreOffice".into())),
                    Err(e) => errs.push(format!("LibreOffice: {e}")),
                }
            }
            _ => match std::panic::catch_unwind(|| basic_docx(path)).unwrap_or_else(|_| {
                Err("the converter stopped unexpectedly on this file".to_string())
            }) {
                Ok(bytes) => {
                    let out = work.join("basic.docx");
                    std::fs::write(&out, bytes).map_err(|e| e.to_string())?;
                    return Ok((out, "Built in (editable text)".into()));
                }
                Err(e) => errs.push(format!("Built-in converter: {e}")),
            },
        }
    }
    Err(if errs.is_empty() {
        "No conversion method is available.".to_string()
    } else {
        errs.join("  |  ")
    })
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
        let result = match std::fs::create_dir_all(&work) {
            Ok(()) => match pdf_to_word_one(f, method, &found, &work) {
                Ok((p, engine)) => {
                    match deliver(&p, &out_folder(f, out_dir), &stem_of(f), "docx") {
                        Ok(out) => done(f, &out, &engine),
                        Err(e) => fail(f, e),
                    }
                }
                Err(e) => fail(f, e),
            },
            Err(e) => fail(f, e.to_string()),
        };
        res.push(result);
        progress(i + 1, n);
    }
    res
}

#[cfg(test)]
mod word_page_tests {
    use super::*;
    use lopdf::dictionary;

    fn pdf_with_page(media_box: [i64; 4]) -> (Document, ObjectId) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.add_object(lopdf::dictionary! {
            "Type" => "Pages",
            "Kids" => Object::Array(Vec::new()),
            "Count" => 0,
        });
        let content_id = doc.add_object(Stream::new(Dictionary::new(), b"q Q".to_vec()));
        let page_id = doc.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => Object::Array(media_box.into_iter().map(Object::Integer).collect()),
            "Contents" => Object::Reference(content_id),
        });
        if let Some(Object::Dictionary(pages)) = doc.objects.get_mut(&pages_id) {
            pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
            pages.set("Count", Object::Integer(1));
        }
        let catalog_id = doc.add_object(lopdf::dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", Object::Reference(catalog_id));
        (doc, page_id)
    }

    #[test]
    fn oversized_page_is_scaled_and_translated_to_word_bounds() {
        let (mut doc, page_id) = pdf_with_page([-100, 25, 3100, 825]);
        assert_eq!(scale_oversized_pages_for_word(&mut doc).unwrap(), 1);
        let (x0, y0, x1, y1) = page_box(&doc, page_id);
        assert_eq!((x0, y0), (0.0, 0.0));
        assert!((x1 - WORD_MAX_PAGE_PT).abs() < 0.1);
        assert!((y1 - 392.5).abs() < 0.1);
        let content = String::from_utf8(doc.get_page_content(page_id).unwrap()).unwrap();
        assert!(content.contains("0.49062500 0 0 0.49062500 49.06250000 -12.26562500 cm"));
        assert!(content.ends_with("\nQ\n"));
    }

    #[test]
    fn word_sized_page_is_left_unchanged() {
        let (mut doc, page_id) = pdf_with_page([0, 0, 612, 792]);
        let original_content = doc.get_page_content(page_id).unwrap();
        assert_eq!(scale_oversized_pages_for_word(&mut doc).unwrap(), 0);
        assert_eq!(page_box(&doc, page_id), (0.0, 0.0, 612.0, 792.0));
        assert_eq!(doc.get_page_content(page_id).unwrap(), original_content);
    }
}
