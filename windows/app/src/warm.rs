//! Profile-guided warming: which file pages an app really uses, and bringing
//! those pages (or an app's own paged-out memory) back into RAM ahead of use.
//!
//! Everything here is a hint to the memory manager. Nothing is locked, and the
//! pages land on the standby list, so a wrong guess costs one disk read and
//! Windows can still reuse the memory at any time.

use crate::util::wide;
use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileSizeEx, OPEN_EXISTING,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEM_COMMIT, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE,
    MEMORY_BASIC_INFORMATION, MapViewOfFile, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY,
    PrefetchVirtualMemory, SEC_IMAGE_NO_EXECUTE, UnmapViewOfFile, VirtualQueryEx,
    WIN32_MEMORY_RANGE_ENTRY,
};
use windows::Win32::System::ProcessStatus::{
    K32GetMappedFileNameW, K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION,
    PROCESS_VM_READ,
};
use windows::core::PCWSTR;

pub const PAGE: u64 = 4096;
/// Gaps up to this many pages are read anyway: one larger read beats two seeks.
const COALESCE_PAGES: u32 = 8;

/// A run of pages inside a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub page: u32,
    pub pages: u32,
}

/// The part of one file an app keeps resident.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileProfile {
    /// NT device path (`\Device\HarddiskVolume3\…`).
    pub path: String,
    /// Mapped as an executable image. Images and plain file data are cached
    /// separately, so they must be warmed through the same kind of mapping.
    pub image: bool,
    pub extents: Vec<Extent>,
}

/// Adds `more` to `all`, joining entries for the same file.
pub fn merge(all: &mut Vec<FileProfile>, more: Vec<FileProfile>) {
    for f in more {
        match all
            .iter_mut()
            .find(|p| p.image == f.image && p.path == f.path)
        {
            Some(p) => {
                p.extents.extend(f.extents);
                p.extents.sort_unstable_by_key(|e| e.page);
                p.extents.dedup_by(|b, a| {
                    let end = a.page + a.pages;
                    let joins = b.page <= end;
                    if joins {
                        a.pages = a.pages.max(b.page + b.pages - a.page);
                    }
                    joins
                });
            }
            None => all.push(f),
        }
    }
}

/// Only files on local volumes: a profile must never make us open a network
/// share, pipe or device.
fn local_file(path: &str) -> bool {
    path.strip_prefix("\\Device\\HarddiskVolume")
        .and_then(|r| r.split_once('\\'))
        .is_some_and(|(n, rest)| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && !rest.contains("..")
        })
}

pub fn serialize(files: &[FileProfile]) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    for f in files {
        let _ = write!(s, "{}\t{}\t", f.image as u8, f.path);
        for (i, e) in f.extents.iter().enumerate() {
            let _ = write!(
                s,
                "{}{:x}+{:x}",
                if i > 0 { "," } else { "" },
                e.page,
                e.pages
            );
        }
        s.push('\n');
    }
    s
}

/// Reads a stored profile, ignoring anything malformed and stopping at `max_bytes`.
pub fn parse(text: &str, max_bytes: u64) -> Vec<FileProfile> {
    let mut left = max_bytes / PAGE;
    let mut out = Vec::new();
    for line in text.lines() {
        let mut f = line.split('\t');
        let (Some(image), Some(path), Some(runs)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if !local_file(path) {
            continue;
        }
        let mut extents = Vec::new();
        for r in runs.split(',') {
            let Some((a, b)) = r.split_once('+') else {
                continue;
            };
            let (Ok(page), Ok(pages)) = (u32::from_str_radix(a, 16), u32::from_str_radix(b, 16))
            else {
                continue;
            };
            if pages == 0 || page.checked_add(pages).is_none() {
                continue;
            }
            if pages as u64 > left {
                break;
            }
            left -= pages as u64;
            extents.push(Extent { page, pages });
        }
        if !extents.is_empty() {
            out.push(FileProfile {
                path: path.to_string(),
                image: image == "1",
                extents,
            });
        }
    }
    out
}

impl FileProfile {
    pub fn bytes(&self) -> u64 {
        self.extents.iter().map(|e| e.pages as u64 * PAGE).sum()
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Option<Handle> {
    unsafe { OpenProcess(access, false, pid) }.ok().map(Handle)
}

/// Walks the committed regions of a process.
fn regions(h: HANDLE, mut f: impl FnMut(&MEMORY_BASIC_INFORMATION) -> bool) {
    let mut addr = 0usize;
    loop {
        let mut m = MEMORY_BASIC_INFORMATION::default();
        let n = unsafe {
            VirtualQueryEx(
                h,
                Some(addr as *const c_void),
                &mut m,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || m.RegionSize == 0 {
            return;
        }
        let blocked = PAGE_GUARD | PAGE_NOACCESS;
        if m.State == MEM_COMMIT && (m.Protect & blocked).0 == 0 && !f(&m) {
            return;
        }
        addr = m.BaseAddress as usize + m.RegionSize;
    }
}

/// Appends the resident runs of `[base, base+len)` as page numbers relative to `origin`.
fn resident(h: HANDLE, origin: usize, base: usize, len: usize, out: &mut Vec<Extent>) {
    const CHUNK: usize = 1024;
    let mut buf = [PSAPI_WORKING_SET_EX_INFORMATION::default(); CHUNK];
    let pages = len / PAGE as usize;
    let mut i = 0;
    while i < pages {
        let n = (pages - i).min(CHUNK);
        for (k, b) in buf[..n].iter_mut().enumerate() {
            b.VirtualAddress = (base + (i + k) * PAGE as usize) as *mut c_void;
        }
        let cb = (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32;
        if !unsafe { K32QueryWorkingSetEx(h, buf.as_mut_ptr().cast(), cb) }.as_bool() {
            return;
        }
        for (k, b) in buf[..n].iter().enumerate() {
            // SAFETY: every bit pattern is valid for the plain `Flags` view; bit 0 = Valid.
            if unsafe { b.VirtualAttributes.Flags } & 1 == 0 {
                continue;
            }
            push_page(
                out,
                ((base - origin) / PAGE as usize + i + k) as u32,
                COALESCE_PAGES,
            );
        }
        i += n;
    }
}

/// Adds one page (in ascending order) to a run list, bridging small gaps.
fn push_page(out: &mut Vec<Extent>, page: u32, gap: u32) {
    if let Some(l) = out.last_mut() {
        let end = l.page + l.pages;
        if page >= l.page && page <= end + gap {
            l.pages = l.pages.max(page + 1 - l.page);
            return;
        }
    }
    out.push(Extent { page, pages: 1 });
}

fn mapped_name(h: HANDLE, addr: usize) -> Option<String> {
    let mut buf = [0u16; 1024];
    let n = unsafe { K32GetMappedFileNameW(h, addr as *const c_void, &mut buf) } as usize;
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n]))
}

/// Which file pages the process has in its working set right now.
pub fn capture(pid: u32) -> Vec<FileProfile> {
    let Some(h) = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ) else {
        return Vec::new();
    };
    let mut out: Vec<(usize, FileProfile, usize)> = Vec::new();
    regions(h.0, |m| {
        let image = m.Type == MEM_IMAGE;
        if !image && m.Type != MEM_MAPPED {
            return true;
        }
        let origin = m.AllocationBase as usize;
        if out.last().is_none_or(|l| l.0 != origin) {
            let Some(path) = mapped_name(h.0, origin).filter(|p| local_file(p)) else {
                return true;
            };
            let p = FileProfile {
                path,
                image,
                extents: Vec::new(),
            };
            out.push((origin, p, 0));
        }
        if let Some(l) = out.last_mut() {
            resident(
                h.0,
                origin,
                m.BaseAddress as usize,
                m.RegionSize,
                &mut l.1.extents,
            );
            l.2 = m.BaseAddress as usize + m.RegionSize - origin;
        }
        true
    });
    out.into_iter()
        // A data view can start anywhere in its file. Only a view as large as the
        // file is known to start at 0.
        .filter(|(_, p, span)| {
            !p.extents.is_empty()
                && (p.image || file_size(&p.path).is_some_and(|s| covers(*span, s)))
        })
        .map(|(_, p, _)| p)
        .collect()
}

fn covers(span: usize, file: u64) -> bool {
    span as u64 >= file && file > 0
}

fn open_file(path: &str) -> Option<Handle> {
    let w = wide(&format!("\\\\?\\GLOBALROOT{path}"));
    unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .ok()
    .map(Handle)
}

fn file_size(path: &str) -> Option<u64> {
    let f = open_file(path)?;
    let mut s = 0i64;
    unsafe { GetFileSizeEx(f.0, &mut s) }.ok()?;
    Some(s as u64)
}

fn prefetch(h: HANDLE, ranges: &[WIN32_MEMORY_RANGE_ENTRY]) -> bool {
    !ranges.is_empty() && unsafe { PrefetchVirtualMemory(h, ranges, 0) }.is_ok()
}

/// Reads the profiled pages of one file into the standby list. Returns bytes asked for.
pub fn warm_file(p: &FileProfile) -> u64 {
    let Some(f) = open_file(&p.path) else {
        return 0;
    };
    let kind = if p.image {
        PAGE_READONLY | SEC_IMAGE_NO_EXECUTE
    } else {
        PAGE_READONLY
    };
    let Ok(map) = (unsafe { CreateFileMappingW(f.0, None, kind, 0, 0, PCWSTR::null()) }) else {
        return 0;
    };
    let map = Handle(map);
    let view = unsafe { MapViewOfFile(map.0, FILE_MAP_READ, 0, 0, 0) };
    if view.Value.is_null() {
        return 0;
    }
    // The file may have been replaced by an update since it was profiled: clamp to the view.
    let me = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };
    let base = view.Value as usize;
    let mut span = 0usize;
    let mut m = MEMORY_BASIC_INFORMATION::default();
    loop {
        let n = unsafe {
            VirtualQueryEx(
                me,
                Some((base + span) as *const c_void),
                &mut m,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || m.AllocationBase as usize != base || m.RegionSize == 0 {
            break;
        }
        span += m.RegionSize;
    }
    let limit = (span as u64 / PAGE) as u32;
    let ranges: Vec<WIN32_MEMORY_RANGE_ENTRY> = p
        .extents
        .iter()
        .filter(|e| e.page < limit)
        .map(|e| WIN32_MEMORY_RANGE_ENTRY {
            VirtualAddress: (base + e.page as usize * PAGE as usize) as *mut c_void,
            NumberOfBytes: e.pages.min(limit - e.page) as usize * PAGE as usize,
        })
        .collect();
    let bytes = ranges.iter().map(|r| r.NumberOfBytes as u64).sum();
    let ok = prefetch(me, &ranges);
    unsafe {
        let _ = UnmapViewOfFile(view);
    }
    if ok { bytes } else { 0 }
}

/// Brings an app's paged-out private memory back. Stops after `max_bytes` of
/// absent pages. Returns the absent bytes asked for (never-touched pages count too).
pub fn swap_in(pid: u32, max_bytes: u64) -> u64 {
    let Some(h) = open(
        pid,
        PROCESS_QUERY_INFORMATION | PROCESS_VM_OPERATION | PROCESS_VM_READ,
    ) else {
        return 0;
    };
    let mut ranges = Vec::new();
    let mut left = max_bytes;
    let mut here = Vec::new();
    regions(h.0, |m| {
        if m.Type == MEM_PRIVATE {
            here.clear();
            let base = m.BaseAddress as usize;
            resident(h.0, base, base, m.RegionSize, &mut here);
            let have: u64 = here.iter().map(|e| e.pages as u64 * PAGE).sum();
            let absent = (m.RegionSize as u64).saturating_sub(have);
            if absent > 0 {
                let n = if absent > left {
                    (m.RegionSize as u64).min(left)
                } else {
                    m.RegionSize as u64
                };
                ranges.push(WIN32_MEMORY_RANGE_ENTRY {
                    VirtualAddress: m.BaseAddress,
                    NumberOfBytes: n as usize,
                });
                left -= absent.min(left);
            }
        }
        left > 0
    });
    if prefetch(h.0, &ranges) {
        max_bytes - left
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_merge_into_runs() {
        let mut v = Vec::new();
        for p in [0, 1, 2, 9, 40, 41] {
            push_page(&mut v, p, COALESCE_PAGES);
        }
        assert_eq!(
            v,
            [Extent { page: 0, pages: 10 }, Extent { page: 40, pages: 2 }]
        );
    }

    #[test]
    fn profiles_merge_and_survive_a_round_trip() {
        let f = |e: &[(u32, u32)]| FileProfile {
            path: r"\Device\HarddiskVolume3\a b.dll".into(),
            image: true,
            extents: e
                .iter()
                .map(|&(page, pages)| Extent { page, pages })
                .collect(),
        };
        let mut all = vec![f(&[(0, 4), (100, 2)])];
        merge(&mut all, vec![f(&[(2, 10), (200, 1)])]);
        assert_eq!(all, [f(&[(0, 12), (100, 2), (200, 1)])]);
        assert_eq!(parse(&serialize(&all), u64::MAX), all);
        assert_eq!(parse(&serialize(&all), 12 * PAGE), [f(&[(0, 12)])]);
    }

    #[test]
    fn stored_profiles_cannot_name_remote_files() {
        for p in [
            r"\Device\Mup\server\share\x.dll",
            r"\Device\NamedPipe\x",
            r"\Device\HarddiskVolume3\..\x",
            r"\Device\HarddiskVolumeX\x",
            r"C:\x",
        ] {
            assert!(parse(&format!("1\t{p}\t0+1\n"), u64::MAX).is_empty(), "{p}");
        }
        assert!(
            parse(
                "1\nx\ty\tz\n1\t\\Device\\HarddiskVolume1\\a\tffffffff+2,q\n",
                1 << 30
            )
            .is_empty()
        );
    }
}
