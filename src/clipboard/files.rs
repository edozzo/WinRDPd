//! Files in the clipboard. Programs here read the files of the client through COM objects, and the
//! client reads the files that programs here copied.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::fs;
use std::io;
use std::mem::ManuallyDrop;
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, DV_E_FORMATETC, DV_E_LINDEX, E_NOTIMPL, E_POINTER, ERROR_INVALID_NAME,
    HWND, OLE_E_ADVISENOTSUPPORTED, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
    STG_E_READFAULT,
};
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE,
    STATFLAG, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR,
    STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::{
    GetClipboardData, IsClipboardFormatAvailable, RegisterClipboardFormatW,
};
use windows::Win32::System::Ole::OleSetClipboard;
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, DragQueryFileW,
    FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME, HDROP,
    IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
};
use windows::core::{BOOL, Error, HRESULT, PCWSTR, Ref, Result, implement};

use super::{OPEN_TIMEOUT, Open, memory_with, with_clipboard};
use crate::share::{FILE_LIMIT, File, Kind, Share, is_safe_path};

/// The number of the standard format for files.
const CF_HDROP: u32 = 15;
/// Read ahead, because every question to the client takes a round trip.
const PART: u64 = 512 * 1024;

/// Returns the files and directories that a program here copied.
pub fn copied(window: HWND) -> Result<Vec<PathBuf>> {
    // SAFETY: the function has no preconditions.
    if unsafe { IsClipboardFormatAvailable(CF_HDROP) }.is_err() {
        return Ok(Vec::new());
    }
    let _open = Open::new(window)?;
    // SAFETY: the clipboard is open, and keeps the handle valid until it closes. The buffer has room
    // for the reported length and a NUL.
    unsafe {
        let drop = HDROP(GetClipboardData(CF_HDROP)?.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        if count as usize > FILE_LIMIT {
            return Err(too_many());
        }
        let path = |index| {
            let mut buffer = vec![0; DragQueryFileW(drop, index, None) as usize + 1];
            let length = DragQueryFileW(drop, index, Some(&mut buffer)) as usize;
            PathBuf::from(String::from_utf16_lossy(&buffer[..length]))
        };
        Ok((0..count).map(path).collect())
    }
}

fn too_many() -> Error {
    Error::new(E_NOTIMPL, "too many files")
}

/// Lists everything below the copied files and directories, each directory before its content.
/// Links inside a directory are left out, because they may lead anywhere.
pub fn describe(copied: Vec<PathBuf>) -> Result<Vec<(File, PathBuf)>> {
    let name_of = |path: &Path| Some(path.file_name()?.to_str()?.to_owned());
    // A drive has no name, and a client cannot get a file whose name the protocol cannot carry.
    let bad_name = || Error::from(ERROR_INVALID_NAME);
    let mut waiting = Vec::new();
    for path in copied {
        let name = name_of(&path).ok_or_else(bad_name)?;
        let metadata = fs::metadata(&path)?;
        waiting.push((name, path, metadata));
    }
    let mut files = Vec::new();
    while let Some((name, path, metadata)) = waiting.pop() {
        if !is_safe_path(&name) {
            return Err(bad_name());
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                let metadata = entry.metadata()?;
                if metadata.is_symlink() {
                    continue;
                }
                let child = name_of(&entry.path()).ok_or_else(bad_name)?;
                waiting.push((format!("{name}\\{child}"), entry.path(), metadata));
                if files.len() + waiting.len() >= FILE_LIMIT {
                    return Err(too_many());
                }
            }
        }
        let file = File {
            path: name,
            kind: if metadata.is_dir() {
                Kind::Directory
            } else {
                Kind::File(Some(metadata.len()))
            },
            modified: metadata.last_write_time(),
        };
        files.push((file, path));
    }
    Ok(files)
}

/// Returns less than the length only at the end of the file.
pub fn read(path: &Path, position: u64, length: usize) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let left = file.metadata()?.len().saturating_sub(position);
    let mut bytes = vec![0; length.min(usize::try_from(left).unwrap_or(length))];
    let mut done = 0;
    while done < bytes.len() {
        match file.seek_read(&mut bytes[done..], position + done as u64)? {
            0 => break,
            count => done += count,
        }
    }
    bytes.truncate(done);
    Ok(bytes)
}

/// Offers files of the client to the programs here.
pub fn take_over(list: u32, files: Vec<File>) -> Result<()> {
    let object: IDataObject = Copied {
        list,
        files,
        is_busy: Cell::new(false),
    }
    .into();
    let start = Instant::now();
    loop {
        // SAFETY: OLE is initialized on this thread, which handles its messages. The clipboard keeps
        // the object alive.
        match unsafe { OleSetClipboard(&object) } {
            Err(error) if start.elapsed() > OPEN_TIMEOUT => return Err(error),
            Err(_) => sleep(Duration::from_millis(10)),
            Ok(()) => return Ok(()),
        }
    }
}

/// Files of the client. Because it is not agile, Windows calls it only on the thread of the
/// clipboard. The same is true for [`Stream`].
#[implement(IDataObject, IDataObjectAsyncCapability, Agile = false)]
struct Copied {
    list: u32,
    files: Vec<File>,
    is_busy: Cell<bool>,
}

/// What a program can ask for.
enum Wanted {
    Descriptions,
    Content,
    DropEffect,
}

fn number(name: PCWSTR) -> u16 {
    // SAFETY: the name is terminated. Registered numbers have 16 bits.
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn formats() -> [(Wanted, FORMATETC); 3] {
    [
        (Wanted::Descriptions, CFSTR_FILEDESCRIPTORW, TYMED_HGLOBAL),
        (Wanted::Content, CFSTR_FILECONTENTS, TYMED_ISTREAM),
        (Wanted::DropEffect, CFSTR_PREFERREDDROPEFFECT, TYMED_HGLOBAL),
    ]
    .map(|(wanted, name, medium)| {
        let format = FORMATETC {
            cfFormat: number(name),
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: medium.0 as u32,
        };
        (wanted, format)
    })
}

/// Finds what a program asks for, and the index of the file.
fn wanted(format: *const FORMATETC) -> Option<(Wanted, i32)> {
    // SAFETY: COM passes null or a valid pointer.
    let format = unsafe { format.as_ref() }?;
    formats()
        .into_iter()
        .find(|(_, known)| {
            format.cfFormat == known.cfFormat
                && format.dwAspect == known.dwAspect
                && format.tymed & known.tymed != 0
        })
        .map(|(wanted, _)| (wanted, format.lindex))
}

impl IDataObject_Impl for Copied_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        const COPY: u32 = 1;
        let (wanted, index) = wanted(format).ok_or(DV_E_FORMATETC)?;
        let bytes = match wanted {
            Wanted::Descriptions => descriptions(&self.files),
            Wanted::DropEffect => COPY.to_le_bytes().to_vec(),
            Wanted::Content => {
                // Programs may leave out the index of the only file.
                let index = if index == -1 && self.files.len() == 1 {
                    0
                } else {
                    u32::try_from(index).map_err(|_| DV_E_LINDEX)?
                };
                let file = self.files.get(index as usize).ok_or(DV_E_LINDEX)?;
                let Kind::File(size) = file.kind else {
                    return Err(DV_E_LINDEX.into());
                };
                let list = self.list;
                let stream = Stream {
                    size,
                    read: Box::new(move |position, length| {
                        let mut bytes = None;
                        with_clipboard(|clipboard| {
                            bytes = clipboard.ask(|id| Share::Read {
                                id,
                                list,
                                index,
                                position,
                                length,
                            });
                        });
                        bytes
                    }),
                    position: Cell::new(0),
                    part: RefCell::default(),
                };
                return Ok(STGMEDIUM {
                    tymed: TYMED_ISTREAM.0 as u32,
                    u: STGMEDIUM_0 {
                        pstm: ManuallyDrop::new(Some(stream.into())),
                    },
                    pUnkForRelease: ManuallyDrop::new(None),
                });
            }
        };
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            // The caller frees it.
            u: STGMEDIUM_0 {
                hGlobal: memory_with(&bytes)?,
            },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(DV_E_FORMATETC.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        wanted(format).map_or(DV_E_FORMATETC, |_| S_OK)
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        // SAFETY: COM passes null or a valid pointer.
        match unsafe { output.as_mut() } {
            Some(output) => {
                output.ptd = std::ptr::null_mut();
                DATA_S_SAMEFORMATETC
            }
            None => E_POINTER,
        }
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        // Explorer reports the result of the paste this way, which changes nothing here.
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        const GET: u32 = 1;
        if direction != GET {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: the function copies the formats, which contain no pointers.
        unsafe { SHCreateStdEnumFmtEtc(&formats().map(|(_, format)| format)) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Lets Explorer copy in the background, so that its windows do not hang meanwhile.
impl IDataObjectAsyncCapability_Impl for Copied_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(true.into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        self.is_busy.set(true);
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.is_busy.get().into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        self.is_busy.set(false);
        Ok(())
    }
}

/// The files as `FILEGROUPDESCRIPTORW`.
fn descriptions(files: &[File]) -> Vec<u8> {
    const DIRECTORY: u32 = 0x10;
    const NORMAL: u32 = 0x80;
    const NAME: usize = 520;
    // At most FILE_LIMIT.
    let mut bytes = (files.len() as u32).to_le_bytes().to_vec();
    for file in files {
        let (attributes, size) = match file.kind {
            Kind::Directory => (DIRECTORY, None),
            Kind::File(size) => (NORMAL, size),
        };
        let mut flags = FD_ATTRIBUTES.0 | FD_PROGRESSUI.0 | FD_UNICODE.0;
        if size.is_some() {
            flags |= FD_FILESIZE.0;
        }
        if file.modified != 0 {
            flags |= FD_WRITESTIME.0;
        }
        bytes.extend(flags.to_le_bytes());
        // Class, icon size and position.
        bytes.extend([0; 32]);
        bytes.extend(attributes.to_le_bytes());
        // Times of creation and last access.
        bytes.extend([0; 16]);
        bytes.extend(file.modified.to_le_bytes());
        let size = size.unwrap_or(0);
        bytes.extend(((size >> 32) as u32).to_le_bytes());
        bytes.extend((size as u32).to_le_bytes());
        let end = bytes.len() + NAME;
        bytes.extend(file.path.encode_utf16().flat_map(u16::to_le_bytes));
        // A safe path leaves room for the NUL.
        bytes.resize(end, 0);
    }
    bytes
}

type ReadPart = Box<dyn Fn(u64, u32) -> Option<Vec<u8>>>;

/// The content of one file of the client.
#[implement(IStream, Agile = false)]
struct Stream {
    size: Option<u64>,
    read: ReadPart,
    position: Cell<u64>,
    /// The last part that the client sent, and where it starts.
    part: RefCell<(u64, Rc<[u8]>)>,
}

impl Stream {
    /// Returns what follows the position, which is nothing at the end of the file.
    fn next(&self) -> Option<(Rc<[u8]>, usize)> {
        let position = self.position.get();
        let (start, part) = &*self.part.borrow();
        if let Some(offset) = position.checked_sub(*start)
            && offset < part.len() as u64
        {
            return Some((Rc::clone(part), offset as usize));
        }
        let left = self.size.map(|size| size.saturating_sub(position));
        let length = left.unwrap_or(PART).min(PART);
        if length == 0 {
            return Some((Rc::default(), 0));
        }
        let part: Rc<[u8]> = (self.read)(position, length as u32)?.into();
        // A file that ends too early must not look complete.
        (!part.is_empty() || left.is_none()).then_some((part, 0))
    }

    fn fill(&self, output: &mut [u8]) -> (usize, HRESULT) {
        let mut done = 0;
        while done < output.len() {
            let Some((part, offset)) = self.next() else {
                return (done, STG_E_READFAULT);
            };
            let available = &part[offset..];
            if available.is_empty() {
                break;
            }
            let count = available.len().min(output.len() - done);
            output[done..done + count].copy_from_slice(&available[..count]);
            done += count;
            let position = self.position.get();
            self.part.replace((position - offset as u64, part));
            self.position.set(position + count as u64);
        }
        (done, S_OK)
    }
}

impl ISequentialStream_Impl for Stream_Impl {
    fn Read(&self, output: *mut c_void, length: u32, read: *mut u32) -> HRESULT {
        if output.is_null() {
            return E_POINTER;
        }
        // SAFETY: the caller supplies a buffer of this length. It may be uninitialized, so it is
        // filled before a reference to it exists. The other pointer is null or valid.
        unsafe {
            output.write_bytes(0, length as usize);
            let buffer = std::slice::from_raw_parts_mut(output.cast::<u8>(), length as usize);
            let (done, result) = self.fill(buffer);
            if let Some(read) = read.as_mut() {
                *read = done as u32;
            }
            result
        }
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Stream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, output: *mut u64) -> Result<()> {
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => self.position.get(),
            STREAM_SEEK_END => self.size.ok_or(STG_E_INVALIDFUNCTION)?,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let position = base
            .checked_add_signed(offset)
            .ok_or(STG_E_INVALIDFUNCTION)?;
        self.position.set(position);
        // SAFETY: COM passes null or a valid pointer.
        if let Some(output) = unsafe { output.as_mut() } {
            *output = position;
        }
        Ok(())
    }

    fn Stat(&self, output: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        // SAFETY: COM passes null or a valid pointer.
        let output = unsafe { output.as_mut() }.ok_or(E_POINTER)?;
        // Nothing asks for the name, which the descriptions contain.
        *output = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.size.unwrap_or(0),
            ..Default::default()
        };
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::Com::IAgileObject;
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::core::Interface as _;

    use super::*;

    fn stream(size: Option<u64>, content: Vec<u8>) -> (Stream, Rc<Cell<usize>>) {
        let questions = Rc::new(Cell::new(0));
        let asked = Rc::clone(&questions);
        let read: ReadPart = Box::new(move |position, length| {
            asked.set(asked.get() + 1);
            let rest = content.get(position as usize..)?;
            Some(rest[..rest.len().min(length as usize)].to_vec())
        });
        let stream = Stream {
            size,
            read,
            position: Cell::new(0),
            part: RefCell::default(),
        };
        (stream, questions)
    }

    #[test]
    fn stream_reads_ahead_and_ends_with_the_file() {
        let content: Vec<u8> = (0..PART as usize + 100)
            .map(|at| (at % 251) as u8)
            .collect();
        for size in [Some(content.len() as u64), None] {
            let (stream, questions) = stream(size, content.clone());
            let mut all = Vec::new();
            loop {
                let mut buffer = [0; 1000];
                let (count, result) = stream.fill(&mut buffer);
                assert_eq!(result, S_OK);
                all.extend_from_slice(&buffer[..count]);
                if count < buffer.len() {
                    break;
                }
            }
            assert!(all == content);
            // Without a size only an empty answer tells the end.
            assert_eq!(questions.get(), if size.is_some() { 2 } else { 3 });
        }
    }

    /// Callers take the count, not the result, as the end of a file.
    #[test]
    fn short_read_at_the_end_is_reported_as_windows_does() {
        // SAFETY: a null handle asks Windows for new memory, which the stream frees.
        let windows = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }.unwrap();
        let (own, _) = stream(Some(4), vec![1; 4]);
        let own: IStream = own.into();
        let mut results = Vec::new();
        for stream in [windows, own] {
            let mut read = 0;
            let mut buffer = [1_u8; 10];
            // SAFETY: the buffer and the count are live locals. Only the first stream can be written.
            unsafe {
                let _ = stream.Write(buffer.as_ptr().cast(), 4, None);
                stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
                let result = stream.Read(buffer.as_mut_ptr().cast(), 10, Some(&mut read));
                results.push((result, read));
            }
        }
        assert_eq!(results, [(S_OK, 4); 2]);
    }

    #[test]
    fn file_that_ends_early_is_an_error() {
        let (stream, _) = stream(Some(10), vec![1; 4]);
        assert_eq!(stream.fill(&mut [0; 10]), (4, STG_E_READFAULT));
    }

    #[test]
    fn stream_works_through_com() {
        let (stream, _) = stream(Some(6), b"abcdef".to_vec());
        let stream: IStream = stream.into();
        let object: IDataObject = Copied {
            list: 0,
            files: Vec::new(),
            is_busy: Cell::new(false),
        }
        .into();
        // Otherwise other programs would reach them on any thread.
        assert!(stream.cast::<IAgileObject>().is_err());
        assert!(object.cast::<IAgileObject>().is_err());
        let mut buffer = [0_u8; 4];
        let mut count = 0;
        let mut position = 0;
        // SAFETY: all pointers are live locals with the given length.
        unsafe {
            stream
                .Seek(-3, STREAM_SEEK_END, Some(&mut position))
                .unwrap();
            stream
                .Read(buffer.as_mut_ptr().cast(), 4, Some(&mut count))
                .unwrap();
            assert!(stream.Seek(-1, STREAM_SEEK_SET, None).is_err());
        }
        assert_eq!((position, count, &buffer), (3, 3, b"def\0"));
    }

    #[test]
    fn descriptions_follow_the_layout_of_windows() {
        use windows::Win32::UI::Shell::FILEDESCRIPTORW;
        let bytes = descriptions(&[
            File {
                path: "a".to_owned(),
                kind: Kind::Directory,
                modified: 0,
            },
            File {
                path: "a\\è".to_owned(),
                kind: Kind::File(Some(0x2_0000_0001)),
                modified: 0x3_0000_0004,
            },
        ]);
        assert_eq!(bytes.len(), 4 + 2 * size_of::<FILEDESCRIPTORW>());
        assert_eq!(bytes[..4], [2, 0, 0, 0]);
        let start = 4 + size_of::<FILEDESCRIPTORW>();
        // SAFETY: the bytes are there, and any value is valid for this packed type.
        let file = unsafe { bytes.as_ptr().add(start).cast::<FILEDESCRIPTORW>().read() };
        assert_eq!(({ file.nFileSizeHigh }, { file.nFileSizeLow }), (2, 1));
        let time = file.ftLastWriteTime;
        assert_eq!((time.dwHighDateTime, time.dwLowDateTime), (3, 4));
        let name = file.cFileName;
        assert_eq!(String::from_utf16_lossy(&name[..4]), "a\\è\0");
    }

    #[test]
    fn directories_come_before_their_content() {
        let root = std::env::temp_dir().join(format!("winrdpd-files-{}", std::process::id()));
        fs::create_dir_all(root.join("one/two")).unwrap();
        fs::write(root.join("one/two/data"), b"0123456789").unwrap();
        let described = describe(vec![root.join("one")]).unwrap();
        let paths: Vec<_> = described.iter().map(|(file, _)| &*file.path).collect();
        assert_eq!(paths, ["one", "one\\two", "one\\two\\data"]);
        let (file, path) = &described[2];
        assert_eq!(file.kind, Kind::File(Some(10)));
        assert_eq!(read(path, 3, 4).unwrap(), b"3456");
        assert_eq!(read(path, 8, 4).unwrap(), b"89");
        assert_eq!(read(path, 99, 4).unwrap(), b"");
        fs::remove_dir_all(root).unwrap();
        // A whole drive.
        assert!(describe(vec![PathBuf::from("C:\\")]).is_err());
    }
}
