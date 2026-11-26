//! Reader for OrcaSlicer's per-vendor preset cache (`<Vendor>.opc`), which
//! Orca 2.5+ installs instead of loose `<Vendor>/<kind>/<name>.json` presets.
//!
//! Layout per Orca's `PresetCacheFormat.cpp` (cache version 2): a 20-byte
//! header, then a little-endian cereal body. Strings and vectors are a u64
//! count followed by their elements.

use std::io;
use std::path::Path;

const MAGIC: u32 = 0x4F52_435A;
const VERSION: u32 = 2;
const HEADER_LEN: usize = 20;

const VECTOR: u16 = 0x4000;
const FLOAT: u16 = 1;
const INT: u16 = 2;
const STRING: u16 = 3;
const PERCENT: u16 = 4;
const FLOAT_OR_PERCENT: u16 = 5;
const POINT: u16 = 6;
const POINT3: u16 = 7;
const BOOL: u16 = 8;
const ENUM: u16 = 9;
const POINTS_GROUPS: u16 = 10 | VECTOR;
const INTS_GROUPS: u16 = 11 | VECTOR;

#[derive(Debug, Clone)]
pub struct VendorCache {
    pub vendor: String,
    pub processes: Vec<CachedPreset>,
    pub filaments: Vec<CachedPreset>,
    pub machines: Vec<CachedPreset>,
}

#[derive(Debug, Clone)]
pub struct CachedPreset {
    pub name: String,
    pub inherits: String,
    /// False for abstract base presets that only exist to be inherited.
    pub instantiable: bool,
    /// `default_print_profile`, when this preset sets it itself.
    pub default_process: Option<String>,
}

pub fn parse_path(path: &Path) -> io::Result<VendorCache> {
    parse_bytes(&std::fs::read(path)?)
}

pub fn parse_bytes(data: &[u8]) -> io::Result<VendorCache> {
    let mut header = Reader { data };
    let (magic, version, body_len) = (header.u32()?, header.u32()?, header.u64()?);
    let body = data.get(HEADER_LEN..).unwrap_or_default();
    if magic != MAGIC || version != VERSION || body_len != body.len() as u64 {
        return Err(invalid("not a version 2 OrcaSlicer preset cache"));
    }

    let mut r = Reader { data: body };
    if r.u32()? != VERSION {
        return Err(invalid("unsupported preset cache body"));
    }
    let vendor = r.string()?;
    r.skip_strings(1)?; // vendor profile version

    let keys = r.string_list()?;
    let type_count = r.u64()?;
    let types: Vec<u16> = r
        .take(type_count, 2)?
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    if keys.len() != types.len() {
        return Err(invalid("option dictionary tables differ in length"));
    }
    r.skip_string_list()?; // enum value names
    let dict = Dict {
        default_process: keys.iter().position(|k| k == "default_print_profile"),
        types,
    };

    skip_vendor_profiles(&mut r)?;
    let processes = read_presets(&mut r, &dict)?;
    let filaments = read_presets(&mut r, &dict)?;
    let machines = read_presets(&mut r, &dict)?;
    r.u64()?; // parse error count
    if !r.data.is_empty() {
        return Err(invalid("trailing data after presets"));
    }
    Ok(VendorCache { vendor, processes, filaments, machines })
}

struct Dict {
    types: Vec<u16>,
    default_process: Option<usize>,
}

fn skip_vendor_profiles(r: &mut Reader) -> io::Result<()> {
    for _ in 0..r.u64()? {
        // map key, name, id, config version, update url, changelog url
        r.skip_strings(6)?;
        for _ in 0..r.u64()? {
            r.skip_strings(3)?; // id, name, model_id
            r.take(1, 1)?; // technology
            r.skip_strings(1)?; // family
            // variants, default_materials, not_support_bed_types
            for _ in 0..3 {
                r.skip_string_list()?;
            }
            r.skip_strings(9)?; // bed model/texture fields, hotend model
        }
        r.skip_string_list()?; // default_filaments
        r.skip_string_list()?; // default_sla_materials
    }
    Ok(())
}

fn read_presets(r: &mut Reader, dict: &Dict) -> io::Result<Vec<CachedPreset>> {
    let mut out = Vec::new();
    for _ in 0..r.u32()? {
        let name = r.string()?;
        r.skip_strings(1)?; // sub_path

        let mut default_process = None;
        for _ in 0..r.u32()? {
            let idx = r.u16()? as usize;
            let ty = *dict.types.get(idx).ok_or_else(|| invalid("option index out of range"))?;
            if ty == STRING && dict.default_process == Some(idx) {
                default_process = Some(r.string()?).filter(|s| !s.is_empty());
            } else {
                skip_value(r, ty)?;
            }
        }

        let inherits = r.string()?;
        r.skip_string_list()?; // includes
        r.skip_strings(1)?; // description
        let instantiable = r.string()? != "false";
        r.skip_strings(2)?; // setting_id, filament_id
        r.skip_string_list()?; // renamed_from
        out.push(CachedPreset { name, inherits, instantiable, default_process });
    }
    Ok(out)
}

fn skip_value(r: &mut Reader, ty: u16) -> io::Result<()> {
    if ty == POINTS_GROUPS || ty == INTS_GROUPS {
        let size = if ty == POINTS_GROUPS { 16 } else { 4 };
        for _ in 0..r.u64()? {
            let n = r.u64()?;
            r.take(n, size)?;
        }
        return Ok(());
    }
    let scalar = ty & !VECTOR;
    if scalar == ENUM {
        // Enums are dictionary indices; index 0 carries a raw i32 instead.
        for _ in 0..r.u32()? {
            if r.u16()? == 0 {
                r.take(4, 1)?;
            }
        }
        return Ok(());
    }
    let count = if ty & VECTOR != 0 { r.u64()? } else { 1 };
    if scalar == STRING {
        return r.skip_strings(count);
    }
    let size = match scalar {
        FLOAT | PERCENT => 8,
        INT => 4,
        FLOAT_OR_PERCENT => 9,
        POINT => 16,
        POINT3 => 24,
        BOOL => 1,
        _ => return Err(invalid("unknown option type")),
    };
    r.take(count, size).map(drop)
}

struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: u64, size: u64) -> io::Result<&'a [u8]> {
        let len = count
            .checked_mul(size)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n <= self.data.len())
            .ok_or_else(|| invalid("truncated preset cache"))?;
        let (head, rest) = self.data.split_at(len);
        self.data = rest;
        Ok(head)
    }

    fn u16(&mut self) -> io::Result<u16> {
        let b = self.take(2, 1)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> io::Result<u32> {
        let b = self.take(4, 1)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> io::Result<u64> {
        let b = self.take(8, 1)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn string(&mut self) -> io::Result<String> {
        let len = self.u64()?;
        Ok(String::from_utf8_lossy(self.take(len, 1)?).into_owned())
    }

    fn string_list(&mut self) -> io::Result<Vec<String>> {
        let count = self.u64()?;
        (0..count).map(|_| self.string()).collect()
    }

    fn skip_strings(&mut self, count: u64) -> io::Result<()> {
        for _ in 0..count {
            let len = self.u64()?;
            self.take(len, 1)?;
        }
        Ok(())
    }

    fn skip_string_list(&mut self) -> io::Result<()> {
        let count = self.u64()?;
        self.skip_strings(count)
    }
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

#[cfg(test)]
pub(crate) mod testing {
    //! Builds cache bytes the way Orca writes them, for tests.

    use super::*;

    pub struct Preset<'a> {
        pub name: &'a str,
        pub inherits: &'a str,
        pub instantiation: &'a str,
        pub default_process: Option<&'a str>,
    }

    pub fn preset<'a>(name: &'a str) -> Preset<'a> {
        Preset { name, inherits: "", instantiation: "true", default_process: None }
    }

    fn string(out: &mut Vec<u8>, s: &str) {
        out.extend((s.len() as u64).to_le_bytes());
        out.extend(s.as_bytes());
    }

    fn strings(out: &mut Vec<u8>, items: &[&str]) {
        out.extend((items.len() as u64).to_le_bytes());
        items.iter().for_each(|s| string(out, s));
    }

    fn presets(out: &mut Vec<u8>, kind: &str, items: &[Preset]) {
        out.extend((items.len() as u32).to_le_bytes());
        for p in items {
            string(out, p.name);
            string(out, &format!("{kind}/{}.json", p.name));
            // One option of every wire shape, then the optional default process.
            out.extend((7 + p.default_process.is_some() as u32).to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(0.2f64.to_le_bytes());
            out.extend(1u16.to_le_bytes());
            out.extend(2u64.to_le_bytes());
            out.extend([0u8; 8]);
            out.extend(2u16.to_le_bytes());
            strings(out, &["G28", "M400"]);
            out.extend(3u16.to_le_bytes());
            out.extend(1u32.to_le_bytes());
            out.extend(1u16.to_le_bytes());
            out.extend(4u16.to_le_bytes());
            out.extend(2u32.to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend((-1i32).to_le_bytes());
            out.extend(1u16.to_le_bytes());
            out.extend(5u16.to_le_bytes());
            out.extend(1u64.to_le_bytes());
            out.extend([0u8; 9]);
            out.extend(6u16.to_le_bytes());
            out.extend(1u64.to_le_bytes());
            out.extend(2u64.to_le_bytes());
            out.extend([0u8; 32]);
            if let Some(process) = p.default_process {
                out.extend(7u16.to_le_bytes());
                string(out, process);
            }
            string(out, p.inherits);
            strings(out, &[]);
            string(out, "");
            string(out, p.instantiation);
            string(out, "");
            string(out, "");
            strings(out, &["old name"]);
        }
    }

    pub fn cache_bytes(
        vendor: &str,
        processes: &[Preset],
        filaments: &[Preset],
        machines: &[Preset],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(VERSION.to_le_bytes());
        string(&mut body, vendor);
        string(&mut body, "02.03.02.60");
        strings(
            &mut body,
            &[
                "layer_height",
                "nozzle_temperature",
                "machine_start_gcode",
                "gcode_flavor",
                "extruder_type",
                "retraction_speed",
                "bed_exclude_areas",
                "default_print_profile",
            ],
        );
        let types = [
            FLOAT,
            INT | VECTOR,
            STRING | VECTOR,
            ENUM,
            ENUM | VECTOR,
            FLOAT_OR_PERCENT | VECTOR,
            POINTS_GROUPS,
            STRING,
        ];
        body.extend((types.len() as u64).to_le_bytes());
        types.iter().for_each(|t| body.extend(t.to_le_bytes()));
        strings(&mut body, &["", "klipper"]);

        // One vendor profile with one printer model.
        body.extend(1u64.to_le_bytes());
        for s in [vendor, vendor, vendor, "2.3.2", "", ""] {
            string(&mut body, s);
        }
        body.extend(1u64.to_le_bytes());
        for s in ["model", "Model", ""] {
            string(&mut body, s);
        }
        body.push(0);
        string(&mut body, "");
        strings(&mut body, &["0.4", "0.6"]);
        strings(&mut body, &["Generic PLA"]);
        strings(&mut body, &[]);
        (0..9).for_each(|_| string(&mut body, ""));
        strings(&mut body, &["Generic PLA"]);
        strings(&mut body, &[]);

        presets(&mut body, "process", processes);
        presets(&mut body, "filament", filaments);
        presets(&mut body, "machine", machines);
        body.extend(0u64.to_le_bytes());

        let mut out = Vec::new();
        out.extend(MAGIC.to_le_bytes());
        out.extend(VERSION.to_le_bytes());
        out.extend((body.len() as u64).to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(body);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{cache_bytes, preset, Preset};
    use super::*;

    fn sample() -> Vec<u8> {
        cache_bytes(
            "Acme",
            &[preset("0.20mm Standard @Acme One")],
            &[preset("Acme PLA")],
            &[
                Preset { instantiation: "false", ..preset("fdm_machine_common") },
                Preset {
                    inherits: "fdm_machine_common",
                    default_process: Some("0.20mm Standard @Acme One"),
                    ..preset("Acme One 0.4 nozzle")
                },
            ],
        )
    }

    #[test]
    fn reads_presets_of_every_kind() {
        let cache = parse_bytes(&sample()).unwrap();
        assert_eq!(cache.vendor, "Acme");
        assert_eq!(cache.processes.len(), 1);
        assert_eq!(cache.filaments[0].name, "Acme PLA");

        let [base, printer] = &cache.machines[..] else { panic!("expected two machines") };
        assert!(!base.instantiable);
        assert!(printer.instantiable);
        assert_eq!(printer.inherits, "fdm_machine_common");
        assert_eq!(printer.default_process.as_deref(), Some("0.20mm Standard @Acme One"));
    }

    #[test]
    fn rejects_damaged_files() {
        let good = sample();
        assert!(parse_bytes(&good[..good.len() - 1]).is_err());
        assert!(parse_bytes(&[]).is_err());

        let mut wrong_magic = good.clone();
        wrong_magic[0] ^= 0xFF;
        assert!(parse_bytes(&wrong_magic).is_err());

        let mut wrong_version = good.clone();
        wrong_version[4] = 3;
        assert!(parse_bytes(&wrong_version).is_err());

        // A length word pointing far past the end must fail, not allocate.
        let mut huge = good;
        huge[HEADER_LEN + 4..HEADER_LEN + 12].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(parse_bytes(&huge).is_err());
    }
}
