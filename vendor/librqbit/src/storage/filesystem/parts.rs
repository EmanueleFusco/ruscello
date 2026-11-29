use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, IoSlice, Write},
    path::PathBuf,
};

use anyhow::Context;
use librqbit_core::constants::CHUNK_SIZE;
use parking_lot::RwLock;

use crate::torrent_state::TorrentMetadata;

use super::opened_file::{OpenedFile, OurFileExt};

pub(super) struct PartFiles {
    root: PathBuf,
    piece_length: u64,
    files: Vec<FilePlacement>,
    state: RwLock<State>,
}

struct FilePlacement {
    offset_in_torrent: u64,
    len: u64,
    padding: bool,
}

struct State {
    selected: Vec<bool>,
    fragments: Vec<BTreeSet<u64>>,
}

impl PartFiles {
    pub(super) fn open(root: PathBuf, metadata: &TorrentMetadata) -> anyhow::Result<Self> {
        let mut fragments = vec![BTreeSet::new(); metadata.file_infos.len()];
        match fs::read_dir(&root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name();
                    if let Some((id, offset)) = name.to_str().and_then(|name| name.split_once('-'))
                        && let (Ok(id), Ok(offset)) = (id.parse::<usize>(), offset.parse::<u64>())
                        && let Some(file) = metadata.file_infos.get(id)
                        && offset < file.len
                        && entry.file_type()?.is_file()
                    {
                        fragments[id].insert(offset);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("reading torrent boundary data"),
        }
        Ok(Self {
            root,
            piece_length: u64::from(metadata.lengths().default_piece_length()),
            files: metadata
                .file_infos
                .iter()
                .map(|info| FilePlacement {
                    offset_in_torrent: info.offset_in_torrent,
                    len: info.len,
                    padding: info.attrs.padding,
                })
                .collect(),
            state: RwLock::new(State {
                selected: vec![true; fragments.len()],
                fragments,
            }),
        })
    }

    fn path(&self, id: usize, offset: u64) -> PathBuf {
        self.root.join(format!("{id}-{offset}"))
    }

    // Each cached file contains just the intersection of a request block and its
    // output file. The layout has no sparse holes, even after out-of-order writes.
    fn fragment(&self, info: &FilePlacement, offset: u64) -> std::ops::Range<u64> {
        let absolute = info.offset_in_torrent + offset;
        let in_piece = absolute % self.piece_length;
        let piece_start = absolute - in_piece;
        let chunk = u64::from(CHUNK_SIZE);
        let chunk_start = in_piece / chunk * chunk;
        let start = (piece_start + chunk_start).saturating_sub(info.offset_in_torrent);
        let end =
            piece_start + (chunk_start + chunk).min(self.piece_length) - info.offset_in_torrent;
        start..end.min(info.len)
    }

    pub(super) fn read(
        &self,
        id: usize,
        file: &OpenedFile,
        mut offset: u64,
        mut buf: &mut [u8],
    ) -> anyhow::Result<()> {
        let info = &self.files[id];
        let state = self.state.read();
        if state.selected[id] || state.fragments[id].is_empty() {
            return file.lock_read()?.pread_exact(offset, buf);
        }
        anyhow::ensure!(
            buf.len() as u64 <= info.len.saturating_sub(offset),
            "invalid file read"
        );
        while !buf.is_empty() {
            let fragment = self.fragment(info, offset);
            let count = buf.len().min(usize::try_from(fragment.end - offset)?);
            let (part, rest) = buf.split_at_mut(count);
            if state.fragments[id].contains(&fragment.start) {
                File::open(self.path(id, fragment.start))?
                    .pread_exact(offset - fragment.start, part)?;
            } else {
                file.lock_read()?.pread_exact(offset, part)?;
            }
            offset += count as u64;
            buf = rest;
        }
        Ok(())
    }

    pub(super) fn write<'a>(
        &self,
        id: usize,
        offset: u64,
        bufs: [IoSlice<'a>; 2],
        write_output: impl FnOnce([IoSlice<'a>; 2]) -> anyhow::Result<usize>,
    ) -> anyhow::Result<usize> {
        {
            let state = self.state.read();
            if state.selected[id] {
                return write_output(bufs);
            }
        }
        let mut state = self.state.write();
        if state.selected[id] {
            return write_output(bufs);
        }
        let info = &self.files[id];
        let count = bufs.iter().map(|buf| buf.len()).sum::<usize>();
        let fragment = self.fragment(info, offset);
        anyhow::ensure!(
            offset == fragment.start && count as u64 == fragment.end - offset,
            "invalid boundary fragment"
        );
        fs::create_dir_all(&self.root)?;
        let mut part = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(self.path(id, offset))?;
        for buf in bufs {
            part.write_all(&buf)?;
        }
        part.sync_data()?;
        state.fragments[id].insert(offset);
        Ok(count)
    }

    pub(super) fn is_fragmented(&self, id: usize) -> bool {
        !self.state.read().fragments[id].is_empty()
    }

    pub(super) fn select(
        &self,
        only_files: Option<&HashSet<usize>>,
        output: &[OpenedFile],
    ) -> anyhow::Result<()> {
        let mut state = self.state.write();
        for (id, info) in self.files.iter().enumerate() {
            let selected = only_files.is_none_or(|files| files.contains(&id));
            if !selected || info.padding {
                continue;
            }
            let resize = !state.selected[id];
            let fragments = &mut state.fragments[id];
            if fragments.is_empty() && !resize {
                continue;
            }

            output[id].ensure_open_for_write()?;
            #[cfg(windows)]
            let file = output[id].try_mark_sparse()?;
            #[cfg(not(windows))]
            let file = output[id].lock_read()?;
            if resize {
                file.set_len(info.len)?;
            }
            for &offset in fragments.iter() {
                let path = self.path(id, offset);
                let expected = self.fragment(info, offset);
                let part = File::open(&path)?;
                if expected.start == offset && part.metadata()?.len() == expected.end - offset {
                    let mut bytes = vec![0; usize::try_from(expected.end - offset)?];
                    part.pread_exact(0, &mut bytes)?;
                    file.pwrite_all(offset, &bytes)?;
                }
            }
            // An already verified range has to survive the move into the selected output.
            if !fragments.is_empty() {
                file.sync_data()?;
            }
            while let Some(&offset) = fragments.first() {
                fs::remove_file(self.path(id, offset))?;
                fragments.remove(&offset);
            }
        }
        for (id, selected) in state.selected.iter_mut().enumerate() {
            *selected = only_files.is_none_or(|files| files.contains(&id));
        }
        Ok(())
    }
}
