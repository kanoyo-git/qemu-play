//! Pure-Rust parser for Android APK display labels (`AndroidManifest.xml` + `resources.arsc`).
//!
//! Handles UTF-8 and UTF-16LE string pools, `<application>` and launcher `<activity>` labels,
//! dense / sparse / 16-bit-offset / compact `resources.arsc` entries, and locale preference.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use zip::ZipArchive;

const RES_STRING_POOL_TYPE: u16 = 0x0001;
const RES_TABLE_TYPE: u16 = 0x0002;
const RES_XML_TYPE: u16 = 0x0003;
const RES_XML_START_ELEMENT_TYPE: u16 = 0x0102;
const RES_XML_END_ELEMENT_TYPE: u16 = 0x0103;
const RES_XML_RESOURCE_MAP_TYPE: u16 = 0x0180;
const RES_TABLE_PACKAGE_TYPE: u16 = 0x0200;
const RES_TABLE_TYPE_TYPE: u16 = 0x0201;

const UTF8_FLAG: u32 = 1 << 8;
const TYPE_REFERENCE: u8 = 0x01;
const TYPE_STRING: u8 = 0x03;

const ATTR_LABEL: u32 = 0x0101_0001;
const ATTR_NAME: u32 = 0x0101_0003;

const FLAG_COMPLEX: u16 = 0x0001;
const FLAG_COMPACT: u16 = 0x0008;
const FLAG_SPARSE: u8 = 0x01;
const FLAG_OFFSET16: u8 = 0x02;

const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ARSC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LABEL_CHARS: usize = 64;

#[derive(Clone, Copy, Debug)]
enum LabelValue {
    StringIdx(u32),
    ResRef(u32),
}

struct StringPool<'a> {
    data: &'a [u8],
    string_count: u32,
    utf8: bool,
    offsets_pos: usize,
    strings_pos: usize,
}

impl<'a> StringPool<'a> {
    fn parse(chunk: &'a [u8]) -> Option<Self> {
        if chunk.len() < 28 || read_u16(chunk, 0)? != RES_STRING_POOL_TYPE {
            return None;
        }
        let header_size = read_u16(chunk, 2)? as usize;
        let chunk_size = read_u32(chunk, 4)? as usize;
        if header_size < 28 || chunk_size > chunk.len() || header_size > chunk_size {
            return None;
        }
        let pool = &chunk[..chunk_size];
        let string_count = read_u32(pool, 8)?;
        let flags = read_u32(pool, 16)?;
        let strings_start = read_u32(pool, 20)? as usize;
        let offsets_end = header_size.checked_add((string_count as usize).checked_mul(4)?)?;
        if offsets_end > pool.len() || strings_start > pool.len() {
            return None;
        }
        Some(Self {
            data: pool,
            string_count,
            utf8: (flags & UTF8_FLAG) != 0,
            offsets_pos: header_size,
            strings_pos: strings_start,
        })
    }

    fn get(&self, idx: u32) -> Option<String> {
        if idx >= self.string_count {
            return None;
        }
        let off_pos = self.offsets_pos + (idx as usize) * 4;
        let rel = read_u32(self.data, off_pos)? as usize;
        let pos = self.strings_pos.checked_add(rel)?;
        if pos >= self.data.len() {
            return None;
        }
        if self.utf8 {
            let mut p = pos;
            let (_char_len, adv1) = read_utf8_len(self.data, p)?;
            p += adv1;
            let (byte_len, adv2) = read_utf8_len(self.data, p)?;
            p += adv2;
            let end = p.checked_add(byte_len)?;
            if end > self.data.len() {
                return None;
            }
            Some(String::from_utf8_lossy(&self.data[p..end]).into_owned())
        } else {
            let mut p = pos;
            let (unit_len, adv) = read_utf16_len(self.data, p)?;
            p += adv;
            let byte_len = unit_len.checked_mul(2)?;
            let end = p.checked_add(byte_len)?;
            if end > self.data.len() {
                return None;
            }
            let mut units = Vec::with_capacity(unit_len);
            let mut i = p;
            while i + 1 < end {
                units.push(u16::from_le_bytes([self.data[i], self.data[i + 1]]));
                i += 2;
            }
            Some(String::from_utf16_lossy(&units))
        }
    }
}

/// Extracts the human-readable app label from an APK archive on disk.
pub fn extract_apk_label_from_zip(apk_path: &Path, preferred_lang: Option<&str>) -> Option<String> {
    let file = File::open(apk_path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;

    let mut manifest_bytes = Vec::new();
    {
        let mut entry = archive.by_name("AndroidManifest.xml").ok()?;
        if entry.size() > MAX_MANIFEST_BYTES {
            return None;
        }
        entry.read_to_end(&mut manifest_bytes).ok()?;
    }

    let arsc_bytes = match archive.by_name("resources.arsc") {
        Ok(mut entry) if entry.size() <= MAX_ARSC_BYTES => {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).ok().map(|_| buf)
        }
        _ => None,
    };

    extract_apk_label_from_bytes(&manifest_bytes, arsc_bytes.as_deref(), preferred_lang)
}

/// Extracts the `<manifest package="...">` identifier from an APK archive on disk.
pub fn extract_apk_package_name_from_zip(apk_path: &Path) -> Option<String> {
    let file = File::open(apk_path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;
    let mut manifest_bytes = Vec::new();
    {
        let mut entry = archive.by_name("AndroidManifest.xml").ok()?;
        if entry.size() > MAX_MANIFEST_BYTES {
            return None;
        }
        entry.read_to_end(&mut manifest_bytes).ok()?;
    }
    extract_apk_package_name_from_bytes(&manifest_bytes)
}

/// Extracts the `<manifest package="...">` identifier from raw binary `AndroidManifest.xml`.
pub fn extract_apk_package_name_from_bytes(manifest_axml: &[u8]) -> Option<String> {
    if manifest_axml.len() < 8 || read_u16(manifest_axml, 0)? != RES_XML_TYPE {
        return None;
    }
    let header_size = read_u16(manifest_axml, 2)? as usize;
    let total_size = (read_u32(manifest_axml, 4)? as usize).min(manifest_axml.len());
    if header_size > total_size {
        return None;
    }
    let mut pool: Option<StringPool<'_>> = None;
    let mut res_map: Vec<u32> = Vec::new();
    let mut pos = header_size;
    while pos + 8 <= total_size {
        let c_type = read_u16(manifest_axml, pos)?;
        let c_hdr = read_u16(manifest_axml, pos + 2)? as usize;
        let c_size = read_u32(manifest_axml, pos + 4)? as usize;
        if c_size < 8 || pos.checked_add(c_size)? > total_size || c_hdr > c_size {
            break;
        }
        let chunk = &manifest_axml[pos..pos + c_size];
        match c_type {
            RES_STRING_POOL_TYPE => pool = StringPool::parse(chunk),
            RES_XML_RESOURCE_MAP_TYPE => {
                res_map.clear();
                let mut i = c_hdr;
                while i + 4 <= c_size {
                    res_map.push(read_u32(chunk, i)?);
                    i += 4;
                }
            }
            RES_XML_START_ELEMENT_TYPE => {
                if let Some(ref sp) = pool {
                    if c_size >= 36 {
                        let name_idx = read_u32(chunk, 20)?;
                        if sp.get(name_idx).as_deref() == Some("manifest") {
                            let attr_start = read_u16(chunk, 24)? as usize;
                            let attr_size = read_u16(chunk, 26)? as usize;
                            let attr_count = read_u16(chunk, 28)? as usize;
                            let attrs_base = 16usize.checked_add(attr_start)?;
                            if let Some(LabelValue::StringIdx(sidx)) = find_attr_value(
                                chunk, attrs_base, attr_size, attr_count, 0, "package", sp,
                                &res_map,
                            ) {
                                let pkg = sp.get(sidx)?;
                                if !pkg.is_empty() && pkg.contains('.') {
                                    return Some(pkg);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        pos += c_size;
    }
    None
}

/// Extracts the human-readable app label from raw binary `AndroidManifest.xml` and optional `resources.arsc`.
pub fn extract_apk_label_from_bytes(
    manifest_axml: &[u8],
    resources_arsc: Option<&[u8]>,
    preferred_lang: Option<&str>,
) -> Option<String> {
    if manifest_axml.len() < 8 || read_u16(manifest_axml, 0)? != RES_XML_TYPE {
        return None;
    }
    let header_size = read_u16(manifest_axml, 2)? as usize;
    let total_size = (read_u32(manifest_axml, 4)? as usize).min(manifest_axml.len());
    if header_size > total_size {
        return None;
    }

    let mut pool: Option<StringPool<'_>> = None;
    let mut res_map: Vec<u32> = Vec::new();
    let mut app_label: Option<LabelValue> = None;
    let mut launcher_label: Option<LabelValue> = None;
    let mut cur_activity_label: Option<LabelValue> = None;
    let mut in_activity = false;
    let mut in_intent_filter = false;
    let mut has_main = false;
    let mut has_launcher = false;
    let mut elem_depth: usize = 0;
    let mut activity_depth: usize = 0;
    let mut filter_depth: usize = 0;

    let mut pos = header_size;
    while pos + 8 <= total_size {
        let c_type = read_u16(manifest_axml, pos)?;
        let c_hdr = read_u16(manifest_axml, pos + 2)? as usize;
        let c_size = read_u32(manifest_axml, pos + 4)? as usize;
        if c_size < 8 || pos.checked_add(c_size)? > total_size || c_hdr > c_size {
            break;
        }
        let chunk = &manifest_axml[pos..pos + c_size];
        match c_type {
            RES_STRING_POOL_TYPE => {
                pool = StringPool::parse(chunk);
            }
            RES_XML_RESOURCE_MAP_TYPE => {
                res_map.clear();
                let mut i = c_hdr;
                while i + 4 <= c_size {
                    res_map.push(read_u32(chunk, i)?);
                    i += 4;
                }
            }
            RES_XML_START_ELEMENT_TYPE => {
                elem_depth += 1;
                if let Some(ref sp) = pool {
                    if c_size >= 36 {
                        let name_idx = read_u32(chunk, 20)?;
                        let elem_name = sp.get(name_idx).unwrap_or_default();
                        let attr_start = read_u16(chunk, 24)? as usize;
                        let attr_size = read_u16(chunk, 26)? as usize;
                        let attr_count = read_u16(chunk, 28)? as usize;
                        let attrs_base = 16usize.checked_add(attr_start)?;

                        if elem_name == "application" {
                            if let Some(v) = find_attr_value(
                                chunk, attrs_base, attr_size, attr_count, ATTR_LABEL, "label", sp,
                                &res_map,
                            ) {
                                app_label = Some(v);
                            }
                        } else if elem_name == "activity" || elem_name == "activity-alias" {
                            in_activity = true;
                            activity_depth = elem_depth;
                            has_main = false;
                            has_launcher = false;
                            cur_activity_label = find_attr_value(
                                chunk, attrs_base, attr_size, attr_count, ATTR_LABEL, "label", sp,
                                &res_map,
                            );
                        } else if in_activity && elem_name == "intent-filter" {
                            in_intent_filter = true;
                            filter_depth = elem_depth;
                            has_main = false;
                            has_launcher = false;
                        } else if in_intent_filter && (elem_name == "action" || elem_name == "category")
                        {
                            if let Some(LabelValue::StringIdx(sidx)) = find_attr_value(
                                chunk, attrs_base, attr_size, attr_count, ATTR_NAME, "name", sp,
                                &res_map,
                            ) {
                                if let Some(val) = sp.get(sidx) {
                                    if elem_name == "action" && val == "android.intent.action.MAIN" {
                                        has_main = true;
                                    } else if elem_name == "category"
                                        && val == "android.intent.category.LAUNCHER"
                                    {
                                        has_launcher = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            RES_XML_END_ELEMENT_TYPE => {
                if in_intent_filter && elem_depth == filter_depth {
                    if has_main && has_launcher && launcher_label.is_none() {
                        launcher_label = cur_activity_label;
                    }
                    in_intent_filter = false;
                }
                if in_activity && elem_depth == activity_depth {
                    in_activity = false;
                    cur_activity_label = None;
                }
                elem_depth = elem_depth.saturating_sub(1);
            }
            _ => {}
        }
        pos += c_size;
    }

    let sp = pool.as_ref()?;
    let lang = preferred_lang
        .map(str::trim)
        .filter(|s| s.len() >= 2)
        .map(|s| s[..2].to_ascii_lowercase());

    for candidate in [app_label, launcher_label].into_iter().flatten() {
        let raw = match candidate {
            LabelValue::StringIdx(idx) => sp.get(idx),
            LabelValue::ResRef(res_id) => {
                resources_arsc.and_then(|arsc| resolve_arsc_string(arsc, res_id, lang.as_deref(), 0))
            }
        };
        if let Some(clean) = raw.and_then(|s| sanitize_label(&s)) {
            return Some(clean);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn find_attr_value(
    chunk: &[u8],
    attrs_base: usize,
    attr_size: usize,
    attr_count: usize,
    target_res_id: u32,
    target_name: &str,
    sp: &StringPool<'_>,
    res_map: &[u32],
) -> Option<LabelValue> {
    if attr_size < 20 {
        return None;
    }
    for i in 0..attr_count {
        let off = attrs_base.checked_add(i.checked_mul(attr_size)?)?;
        if off + 20 > chunk.len() {
            break;
        }
        let name_idx = read_u32(chunk, off + 4)?;
        let by_id = res_map.get(name_idx as usize).copied() == Some(target_res_id);
        let by_name = !by_id && sp.get(name_idx).as_deref() == Some(target_name);
        if !by_id && !by_name {
            continue;
        }
        let val_type = chunk[off + 15];
        let val_data = read_u32(chunk, off + 16)?;
        match val_type {
            TYPE_STRING => return Some(LabelValue::StringIdx(val_data)),
            TYPE_REFERENCE if val_data != 0 => return Some(LabelValue::ResRef(val_data)),
            _ => {
                let raw_idx = read_u32(chunk, off + 8)?;
                if raw_idx != u32::MAX {
                    return Some(LabelValue::StringIdx(raw_idx));
                }
            }
        }
    }
    None
}

fn resolve_arsc_string(
    arsc: &[u8],
    res_id: u32,
    preferred_lang: Option<&str>,
    depth: u8,
) -> Option<String> {
    if depth >= 4 || arsc.len() < 12 || read_u16(arsc, 0)? != RES_TABLE_TYPE {
        return None;
    }
    let table_hdr = read_u16(arsc, 2)? as usize;
    let total_size = (read_u32(arsc, 4)? as usize).min(arsc.len());
    if table_hdr < 12 || table_hdr > total_size {
        return None;
    }

    let target_pkg = (res_id >> 24) & 0xff;
    let target_type = (res_id >> 16) & 0xff;
    let target_entry = res_id & 0xffff;

    let mut global_pool: Option<StringPool<'_>> = None;
    let mut best: Option<(i32, u8, u32)> = None;

    let mut pos = table_hdr;
    while pos + 8 <= total_size {
        let c_type = read_u16(arsc, pos)?;
        let c_hdr = read_u16(arsc, pos + 2)? as usize;
        let c_size = read_u32(arsc, pos + 4)? as usize;
        if c_size < 8 || pos.checked_add(c_size)? > total_size || c_hdr > c_size {
            break;
        }
        let chunk = &arsc[pos..pos + c_size];
        if c_type == RES_STRING_POOL_TYPE && global_pool.is_none() {
            global_pool = StringPool::parse(chunk);
        } else if c_type == RES_TABLE_PACKAGE_TYPE && c_size >= 12 {
            let pkg_id = read_u32(chunk, 8)?;
            if pkg_id == target_pkg {
                let mut sub = c_hdr;
                while sub + 8 <= c_size {
                    let s_type = read_u16(chunk, sub)?;
                    let s_hdr = read_u16(chunk, sub + 2)? as usize;
                    let s_size = read_u32(chunk, sub + 4)? as usize;
                    if s_size < 8 || sub.checked_add(s_size)? > c_size || s_hdr > s_size {
                        break;
                    }
                    if s_type == RES_TABLE_TYPE_TYPE && s_size >= 20 {
                        let tchunk = &chunk[sub..sub + s_size];
                        if tchunk[8] as u32 == target_type {
                            if let Some((val_type, val_data)) =
                                lookup_type_entry(tchunk, s_hdr, target_entry)
                            {
                                if matches!(val_type, TYPE_STRING | TYPE_REFERENCE) {
                                    let score = score_config(tchunk, preferred_lang);
                                    if best.is_none_or(|(bs, _, _)| score > bs) {
                                        best = Some((score, val_type, val_data));
                                    }
                                }
                            }
                        }
                    }
                    sub += s_size;
                }
            }
        }
        pos += c_size;
    }

    let (_, val_type, val_data) = best?;
    match val_type {
        TYPE_STRING => global_pool.as_ref()?.get(val_data),
        TYPE_REFERENCE if val_data != 0 && val_data != res_id => {
            resolve_arsc_string(arsc, val_data, preferred_lang, depth + 1)
        }
        _ => None,
    }
}

fn lookup_type_entry(tchunk: &[u8], hdr_size: usize, target_entry: u32) -> Option<(u8, u32)> {
    let flags = tchunk[9];
    let entry_count = read_u32(tchunk, 12)?;
    let entries_start = read_u32(tchunk, 16)? as usize;
    if entries_start > tchunk.len() {
        return None;
    }

    let rel_off: usize = if (flags & FLAG_SPARSE) != 0 {
        let mut found = None;
        for i in 0..(entry_count as usize) {
            let p = hdr_size.checked_add(i.checked_mul(4)?)?;
            if p + 4 > entries_start {
                break;
            }
            let idx = read_u16(tchunk, p)? as u32;
            if idx == target_entry {
                found = Some((read_u16(tchunk, p + 2)? as usize) * 4);
                break;
            }
        }
        found?
    } else if (flags & FLAG_OFFSET16) != 0 {
        if target_entry >= entry_count {
            return None;
        }
        let p = hdr_size.checked_add((target_entry as usize).checked_mul(2)?)?;
        if p + 2 > entries_start {
            return None;
        }
        let off16 = read_u16(tchunk, p)?;
        if off16 == 0xffff {
            return None;
        }
        (off16 as usize) * 4
    } else {
        if target_entry >= entry_count {
            return None;
        }
        let p = hdr_size.checked_add((target_entry as usize).checked_mul(4)?)?;
        if p + 4 > entries_start {
            return None;
        }
        let off32 = read_u32(tchunk, p)?;
        if off32 == u32::MAX {
            return None;
        }
        off32 as usize
    };

    let entry_pos = entries_start.checked_add(rel_off)?;
    if entry_pos + 8 > tchunk.len() {
        return None;
    }
    let entry_size = read_u16(tchunk, entry_pos)? as usize;
    let entry_flags = read_u16(tchunk, entry_pos + 2)?;
    if (entry_flags & FLAG_COMPACT) != 0 {
        let val_type = ((entry_flags >> 8) & 0xff) as u8;
        let val_data = read_u32(tchunk, entry_pos + 4)?;
        return Some((val_type, val_data));
    }
    if (entry_flags & FLAG_COMPLEX) != 0 {
        return None;
    }
    let val_pos = entry_pos.checked_add(entry_size)?;
    if val_pos + 8 > tchunk.len() {
        return None;
    }
    let val_type = tchunk[val_pos + 3];
    let val_data = read_u32(tchunk, val_pos + 4)?;
    Some((val_type, val_data))
}

fn score_config(tchunk: &[u8], preferred_lang: Option<&str>) -> i32 {
    if tchunk.len() < 32 {
        return 0;
    }
    let mcc = read_u16(tchunk, 24).unwrap_or(0);
    let mnc = read_u16(tchunk, 26).unwrap_or(0);
    let lang = [tchunk[28], tchunk[29]];
    let country = [tchunk[30], tchunk[31]];

    let mut score = if let Some(pref) = preferred_lang {
        let pb = pref.as_bytes();
        if lang[0].eq_ignore_ascii_case(&pb[0]) && lang[1].eq_ignore_ascii_case(&pb[1]) {
            1000
        } else if lang == [0, 0] && country == [0, 0] {
            600
        } else if lang == *b"en" {
            400
        } else {
            100
        }
    } else if lang == [0, 0] && country == [0, 0] {
        1000
    } else if lang == *b"en" {
        800
    } else {
        100
    };

    if country == [0, 0] {
        score += 20;
    }
    if mcc != 0 || mnc != 0 {
        score -= 50;
    }
    score
}

fn sanitize_label(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && *c != '|')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    let truncated: String = cleaned.chars().take(MAX_LABEL_CHARS).collect();
    Some(truncated)
}

fn read_u16(buf: &[u8], off: usize) -> Option<u16> {
    let b = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    let b = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_utf8_len(buf: &[u8], pos: usize) -> Option<(usize, usize)> {
    let b0 = *buf.get(pos)?;
    if (b0 & 0x80) != 0 {
        let b1 = *buf.get(pos + 1)?;
        Some(((((b0 & 0x7f) as usize) << 8) | (b1 as usize), 2))
    } else {
        Some((b0 as usize, 1))
    }
}

fn read_utf16_len(buf: &[u8], pos: usize) -> Option<(usize, usize)> {
    let w0 = read_u16(buf, pos)? as usize;
    if (w0 & 0x8000) != 0 {
        let w1 = read_u16(buf, pos + 2)? as usize;
        Some((((w0 & 0x7fff) << 16) | w1, 4))
    } else {
        Some((w0, 2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn build_string_pool(strings: &[&str], utf8: bool) -> Vec<u8> {
        let mut offsets = Vec::new();
        let mut payload = Vec::new();
        for s in strings {
            offsets.push(payload.len() as u32);
            if utf8 {
                let u16_len = s.encode_utf16().count();
                payload.push(u16_len as u8);
                payload.push(s.len() as u8);
                payload.extend_from_slice(s.as_bytes());
                payload.push(0);
            } else {
                let units: Vec<u16> = s.encode_utf16().collect();
                payload.extend_from_slice(&(units.len() as u16).to_le_bytes());
                for u in units {
                    payload.extend_from_slice(&u.to_le_bytes());
                }
                payload.extend_from_slice(&0u16.to_le_bytes());
            }
        }
        while payload.len() % 4 != 0 {
            payload.push(0);
        }
        let strings_start = 28 + offsets.len() * 4;
        let total = strings_start + payload.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&RES_STRING_POOL_TYPE.to_le_bytes());
        out.extend_from_slice(&28u16.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(if utf8 { UTF8_FLAG } else { 0 }).to_le_bytes());
        out.extend_from_slice(&(strings_start as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for off in offsets {
            out.extend_from_slice(&off.to_le_bytes());
        }
        out.extend_from_slice(&payload);
        out
    }

    fn build_axml(label_type: u8, label_data: u32, strings: &[&str], utf8: bool) -> Vec<u8> {
        let pool = build_string_pool(strings, utf8);
        let mut res_map = Vec::new();
        let map_size = 8 + 4;
        res_map.extend_from_slice(&RES_XML_RESOURCE_MAP_TYPE.to_le_bytes());
        res_map.extend_from_slice(&8u16.to_le_bytes());
        res_map.extend_from_slice(&(map_size as u32).to_le_bytes());
        res_map.extend_from_slice(&ATTR_LABEL.to_le_bytes());

        // start element: <application android:label="...">
        let mut elem = Vec::new();
        let elem_size = 16 + 20 + 20;
        elem.extend_from_slice(&RES_XML_START_ELEMENT_TYPE.to_le_bytes());
        elem.extend_from_slice(&16u16.to_le_bytes());
        elem.extend_from_slice(&(elem_size as u32).to_le_bytes());
        elem.extend_from_slice(&1u32.to_le_bytes()); // line
        elem.extend_from_slice(&u32::MAX.to_le_bytes()); // comment
        elem.extend_from_slice(&u32::MAX.to_le_bytes()); // ns
        elem.extend_from_slice(&1u32.to_le_bytes()); // name = "application"
        elem.extend_from_slice(&20u16.to_le_bytes()); // attr_start
        elem.extend_from_slice(&20u16.to_le_bytes()); // attr_size
        elem.extend_from_slice(&1u16.to_le_bytes()); // attr_count
        elem.extend_from_slice(&0u16.to_le_bytes()); // id_idx
        elem.extend_from_slice(&0u16.to_le_bytes()); // class_idx
        elem.extend_from_slice(&0u16.to_le_bytes()); // style_idx
        // attr
        elem.extend_from_slice(&u32::MAX.to_le_bytes()); // ns
        elem.extend_from_slice(&0u32.to_le_bytes()); // name = index 0 ("label")
        elem.extend_from_slice(&u32::MAX.to_le_bytes()); // raw
        elem.extend_from_slice(&8u16.to_le_bytes()); // value size
        elem.push(0); // res0
        elem.push(label_type);
        elem.extend_from_slice(&label_data.to_le_bytes());

        let total = 8 + pool.len() + res_map.len() + elem.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&RES_XML_TYPE.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&pool);
        out.extend_from_slice(&res_map);
        out.extend_from_slice(&elem);
        out
    }

    fn build_type_chunk(
        lang: [u8; 2],
        str_idx: u32,
        sparse: bool,
        compact: bool,
    ) -> Vec<u8> {
        let hdr_size = 84u16;
        let offset_bytes = 4usize;
        let entries_start = (hdr_size as usize) + offset_bytes;
        let entry_len = if compact { 8usize } else { 16usize };
        let total = entries_start + entry_len;
        let mut out = vec![0u8; total];
        out[0..2].copy_from_slice(&RES_TABLE_TYPE_TYPE.to_le_bytes());
        out[2..4].copy_from_slice(&hdr_size.to_le_bytes());
        out[4..8].copy_from_slice(&(total as u32).to_le_bytes());
        out[8] = 0x01; // type id
        out[9] = if sparse { FLAG_SPARSE } else { 0 };
        out[12..16].copy_from_slice(&1u32.to_le_bytes()); // entry count
        out[16..20].copy_from_slice(&(entries_start as u32).to_le_bytes());
        out[20..24].copy_from_slice(&64u32.to_le_bytes()); // config size
        out[28..30].copy_from_slice(&lang);
        if sparse {
            out[hdr_size as usize..hdr_size as usize + 2].copy_from_slice(&0u16.to_le_bytes());
            out[hdr_size as usize + 2..hdr_size as usize + 4].copy_from_slice(&0u16.to_le_bytes());
        }
        if compact {
            let flags = FLAG_COMPACT | ((TYPE_STRING as u16) << 8);
            out[entries_start..entries_start + 2].copy_from_slice(&0u16.to_le_bytes());
            out[entries_start + 2..entries_start + 4].copy_from_slice(&flags.to_le_bytes());
            out[entries_start + 4..entries_start + 8].copy_from_slice(&str_idx.to_le_bytes());
        } else {
            out[entries_start..entries_start + 2].copy_from_slice(&8u16.to_le_bytes());
            out[entries_start + 8..entries_start + 10].copy_from_slice(&8u16.to_le_bytes());
            out[entries_start + 11] = TYPE_STRING;
            out[entries_start + 12..entries_start + 16].copy_from_slice(&str_idx.to_le_bytes());
        }
        out
    }

    fn build_arsc(strings: &[&str], utf8: bool, types: Vec<Vec<u8>>) -> Vec<u8> {
        let pool = build_string_pool(strings, utf8);
        let types_len: usize = types.iter().map(Vec::len).sum();
        let pkg_hdr = 288u16;
        let pkg_size = (pkg_hdr as usize) + types_len;
        let mut pkg = vec![0u8; pkg_hdr as usize];
        pkg[0..2].copy_from_slice(&RES_TABLE_PACKAGE_TYPE.to_le_bytes());
        pkg[2..4].copy_from_slice(&pkg_hdr.to_le_bytes());
        pkg[4..8].copy_from_slice(&(pkg_size as u32).to_le_bytes());
        pkg[8..12].copy_from_slice(&0x7fu32.to_le_bytes());
        for t in types {
            pkg.extend_from_slice(&t);
        }

        let total = 12 + pool.len() + pkg.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&RES_TABLE_TYPE.to_le_bytes());
        out.extend_from_slice(&12u16.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&pool);
        out.extend_from_slice(&pkg);
        out
    }

    #[test]
    fn parses_direct_axml_label_utf8_and_utf16() {
        let axml8 = build_axml(TYPE_STRING, 2, &["label", "application", "Pixel Wheels"], true);
        assert_eq!(
            extract_apk_label_from_bytes(&axml8, None, Some("ru")).as_deref(),
            Some("Pixel Wheels")
        );

        let axml16 = build_axml(TYPE_STRING, 2, &["label", "application", "Standoff 2"], false);
        assert_eq!(
            extract_apk_label_from_bytes(&axml16, None, None).as_deref(),
            Some("Standoff 2")
        );
    }

    #[test]
    fn resolves_arsc_locale_sparse_and_compact_entries() {
        let axml = build_axml(TYPE_REFERENCE, 0x7f01_0000, &["label", "application"], true);
        let arsc = build_arsc(
            &["Hill Climb Racing 2", "Гонки 2"],
            true,
            vec![
                build_type_chunk([0, 0], 0, false, false),
                build_type_chunk(*b"ru", 1, true, true),
            ],
        );
        assert_eq!(
            extract_apk_label_from_bytes(&axml, Some(&arsc), Some("en")).as_deref(),
            Some("Hill Climb Racing 2")
        );
        assert_eq!(
            extract_apk_label_from_bytes(&axml, Some(&arsc), Some("ru")).as_deref(),
            Some("Гонки 2")
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let apk = tmp.path().join("test.apk");
        {
            let file = File::create(&apk).expect("create");
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            zip.start_file("AndroidManifest.xml", opts).expect("manifest");
            zip.write_all(&axml).expect("write manifest");
            zip.start_file("resources.arsc", opts).expect("arsc");
            zip.write_all(&arsc).expect("write arsc");
            zip.finish().expect("finish");
        }
        assert_eq!(
            extract_apk_label_from_zip(&apk, Some("ru")).as_deref(),
            Some("Гонки 2")
        );
    }
}
