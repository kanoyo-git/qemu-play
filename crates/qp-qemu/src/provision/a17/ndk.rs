//! Extract just the ARM64 runtime from the pinned emulator image. No loop devices or root.
use super::*;
use erofs_rs::{backend::MmapImage, EroFS};
use goblin::elf::{
    program_header::{PF_W, PT_LOAD},
    Elf,
};
use std::io;

fn system_image(zip_path: &Path) -> QemuResult<EroFS<MmapImage>> {
    let mut archive = zip::ZipArchive::new(File::open(zip_path)?).map_err(invalid)?;
    let mut disk = archive.by_name("x86_64/system.img").map_err(invalid)?;
    // GPT entry #2 in r08. Reject changes to the layout before consuming the LP table.
    let mut gpt = [0; 4096];
    disk.read_exact(&mut gpt)?;
    if &gpt[512..520] != b"EFI PART" || &gpt[0x4b8..0x4c2] != b"s\0u\0p\0e\0r\0" {
        return Err(invalid("expected GPT partition 2: super"));
    }
    let super_start = u64::from_le_bytes(gpt[0x4a0..0x4a8].try_into().unwrap()) * 512;
    skip(&mut disk, super_start, gpt.len())?;
    let mut lp = [0; 16384];
    disk.read_exact(&mut lp)?;
    // LP v10.0, 128-byte header. system is the first partition with one linear extent.
    if lp[0x1000..0x1004] != 0x616c4467u32.to_le_bytes()
        || &lp[0x3000..0x3008] != b"0PLA\x0a\0\0\0"
        || &lp[0x3080..0x3087] != b"system\0"
        || lp[0x30a8..0x30b0] != [0, 0, 0, 0, 1, 0, 0, 0]
        || lp[0x305c..0x3060] != 260u32.to_le_bytes()
        || lp[0x318c..0x3190] != [0; 4]
    {
        return Err(invalid("unexpected LP system extent"));
    }
    let size = u64::from_le_bytes(lp[0x3184..0x318c].try_into().unwrap()) * 512;
    let offset = u64::from_le_bytes(lp[0x3190..0x3198].try_into().unwrap()) * 512;
    skip(&mut disk, offset, lp.len())?;
    let mut tmp = tempfile::tempfile_in(zip_path.parent().unwrap())?;
    if io::copy(&mut disk.take(size), &mut tmp)? != size {
        return Err(invalid("truncated EROFS system partition"));
    }
    // SAFETY: this anonymous file has a single handle, dropped without further writes.
    EroFS::new(unsafe { MmapImage::new_from_file(&tmp)? }).map_err(invalid)
}

fn skip(reader: &mut impl Read, offset: u64, consumed: usize) -> QemuResult<()> {
    let remaining = offset
        .checked_sub(consumed as u64)
        .ok_or_else(|| invalid("overlapping partitions"))?;
    if io::copy(&mut reader.take(remaining), &mut io::sink())? != remaining {
        return Err(invalid("truncated GPT disk"));
    }
    Ok(())
}

fn replace(data: &mut [u8], from: &[u8], to: &[u8]) -> QemuResult<usize> {
    if from.is_empty() || from.len() != to.len() {
        return Err(invalid("replacement would change ELF size"));
    }
    let mut count = 0;
    let mut tail = data;
    while let Some(i) = tail.windows(from.len()).position(|v| v == from) {
        tail[i..i + to.len()].copy_from_slice(to);
        tail = &mut tail[i + to.len()..];
        count += 1;
    }
    Ok(count)
}

// The Google linker uses 16 KiB alignment. Avoid PROT_NONE holes on 4 KiB
// kernels. Writable segments must keep their original file backing (RELRO).
fn close_pt_load_gaps(data: &mut [u8]) -> QemuResult<()> {
    let elf = Elf::parse(data).map_err(invalid)?;
    if !elf.is_64 || !elf.little_endian || elf.header.e_phentsize != 56 {
        return Err(invalid("expected ELF64 LE program headers"));
    }
    let start = elf.header.e_phoff as usize;
    let loads: Vec<_> = elf
        .program_headers
        .into_iter()
        .enumerate()
        .filter(|(_, ph)| ph.p_type == PT_LOAD)
        .collect();
    if loads.len() < 2 {
        return Err(invalid("missing PT_LOAD segments"));
    }
    for pair in loads.windows(2) {
        let (index, ph) = &pair[0];
        let span = pair[1]
            .1
            .p_vaddr
            .checked_sub(ph.p_vaddr)
            .ok_or_else(|| invalid("unordered PT_LOAD"))?;
        if span <= ph.p_memsz {
            continue;
        }
        let off = start + index * 56;
        if ph.p_flags & PF_W == 0 {
            let gap = data
                .get(ph.p_offset as usize..)
                .and_then(|b| b.get(ph.p_filesz as usize..span as usize))
                .ok_or_else(|| invalid("PT_LOAD gap outside ELF"))?;
            if gap.iter().any(|&v| v != 0) {
                return Err(invalid("non-zero PT_LOAD gap"));
            }
            data[off + 32..off + 40].copy_from_slice(&span.to_le_bytes());
        }
        data[off + 40..off + 48].copy_from_slice(&span.to_le_bytes());
    }
    Ok(())
}

fn verify_soname(data: &[u8], name: &str) -> QemuResult<()> {
    if Elf::parse(data).map_err(invalid)?.soname != Some(name) {
        return Err(invalid(format!("expected DT_SONAME={name}")));
    }
    Ok(())
}

pub(super) fn stage(zip: &Path, system: &Path) -> QemuResult<()> {
    let image = system_image(zip)?;
    let read = |rel: &str| -> QemuResult<Vec<u8>> {
        let mut bytes = Vec::new();
        image
            .open(format!("/system/{rel}").as_str())
            .map_err(invalid)?
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    fs::create_dir_all(system.join("bin/ndk64"))?;
    fs::create_dir_all(system.join("lib64/ndk64"))?;
    let mut ndk = read("lib64/libndk_translation.so")?;
    let mut linker = read("bin/arm64/linker64")?;
    for bytes in [&mut ndk, &mut linker] {
        replace(
            bytes,
            b"/system/etc/ld.config.arm64.txt",
            b"/system/etc/ld.config.ndk64.txt",
        )?;
        replace(bytes, b"/system/lib64/arm64/", b"/system/lib64/ndk64/")?;
    }
    replace(
        &mut linker,
        b"/system/lib64/arm64\0",
        b"/system/lib64/ndk64\0",
    )?;
    close_pt_load_gaps(&mut linker)?;
    fs::write(system.join("bin/ndk64/linker64"), linker)?;
    if replace(&mut ndk, b"arm64/linker64", b"ndk64/linker64")? == 0
        || replace(
            &mut ndk,
            b"/system/lib64/libberberis_exec_region.so",
            b"/system/lib64/libndk_exec_region_emu3.so",
        )? == 0
    {
        return Err(invalid("missing API 37 NDK runtime paths"));
    }
    replace(&mut ndk, b"arm64/app_process64", b"ndk64/app_process64")?;
    replace(
        &mut ndk,
        b"arm64/libnative_bridge_vdso.so",
        b"ndk64/libnative_bridge_vdso.so",
    )?;
    verify_soname(&ndk, "libndk_translation.so")?;
    fs::write(system.join("lib64/libndk_translation_iso.so"), ndk)?;
    let mut region = read("lib64/libberberis_exec_region.so")?;
    if replace(
        &mut region,
        b"libberberis_exec_region.so",
        b"libndk_exec_region_emu3.so",
    )? == 0
    {
        return Err(invalid("missing exec region SONAME"));
    }
    verify_soname(&region, "libndk_exec_region_emu3.so")?;
    fs::write(system.join("lib64/libndk_exec_region_emu3.so"), region)?;
    fs::write(
        system.join("bin/ndk64/app_process64"),
        read("bin/arm64/app_process64")?,
    )?;
    let mut ld = read("etc/ld.config.arm64.txt")?;
    replace(&mut ld, b"/arm64", b"/ndk64")?;
    fs::write(system.join("etc/ld.config.ndk64.txt"), ld)?;
    for item in image.read_dir("/system/lib64").map_err(invalid)? {
        let item = item.map_err(invalid)?;
        let name = std::str::from_utf8(item.dir_entry.file_name()).map_err(invalid)?;
        if name.starts_with("libproxy_arm64_to_x86_64_") && name.ends_with(".so") {
            fs::write(
                system.join("lib64").join(name),
                read(&format!("lib64/{name}"))?,
            )?;
        }
    }
    for item in image.walk_dir("/system/lib64/arm64").map_err(invalid)? {
        let item = item.map_err(invalid)?;
        let path = item.dir_entry.path();
        let name = path
            .to_str()
            .and_then(|s| s.strip_prefix("/system/lib64/arm64/"))
            .ok_or_else(|| invalid("bad ARM64 library path"))?;
        if !is_safe_archive_entry(name) {
            return Err(invalid("unsafe ARM64 library path"));
        }
        let target = system.join("lib64/ndk64").join(name);
        if item.inode.is_dir() {
            fs::create_dir_all(target)?;
        } else {
            fs::write(target, read(&format!("lib64/arm64/{name}"))?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn elf_edits_preserve_lengths_and_reject_wrong_input() {
        let mut bytes = *b"arm64/linker64\0arm64/linker64";
        assert!(replace(&mut bytes, b"arm64", b"x86").is_err());
        assert_eq!(replace(&mut bytes, b"arm64", b"ndk64").unwrap(), 2);
        assert_eq!(&bytes, b"ndk64/linker64\0ndk64/linker64");
        assert!(close_pt_load_gaps(&mut bytes).is_err());
    }
}
