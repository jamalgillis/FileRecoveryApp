use std::collections::VecDeque;

use crate::{BadRange, BlockSource, CancelToken, Result, source::read_tolerant};

const BLOCK: u64 = 256 * 1024;
const CACHED_BLOCKS: usize = 16;

/// Cached reads relative to the start of a candidate file. Positions past the
/// end of the window read as missing, never as an error.
pub struct Reader<'a> {
    source: &'a dyn BlockSource,
    cancel: CancelToken,
    /// Most recently used last.
    cache: VecDeque<(u64, Vec<u8>)>,
    bad: Vec<BadRange>,
    start: u64,
    end: u64,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(source: &'a dyn BlockSource, cancel: CancelToken) -> Self {
        Self {
            source,
            cancel,
            cache: VecDeque::new(),
            bad: Vec::new(),
            start: 0,
            end: source.len(),
        }
    }

    pub(crate) fn source_len(&self) -> u64 {
        self.source.len()
    }

    pub(crate) fn set_window(&mut self, start: u64, end: u64) {
        (self.start, self.end) = (start, end);
    }

    /// Bytes between the candidate's start and the end of the window.
    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The longest cached run starting at `pos`; empty only at the end.
    pub fn chunk(&mut self, pos: u64) -> Result<&[u8]> {
        if pos >= self.len() {
            return Ok(&[]);
        }
        let absolute = self.start + pos;
        let block = absolute / BLOCK;
        match self.cache.iter().rposition(|(b, _)| *b == block) {
            Some(i) if i + 1 == self.cache.len() => {}
            Some(i) => {
                let entry = self.cache.remove(i).expect("index came from the cache");
                self.cache.push_back(entry);
            }
            None => {
                let offset = block * BLOCK;
                let mut data = if self.cache.len() == CACHED_BLOCKS {
                    self.cache.pop_front().expect("cache is full").1
                } else {
                    Vec::new()
                };
                data.resize((self.source.len() - offset).min(BLOCK) as usize, 0);
                read_tolerant(self.source, &mut data, offset, &self.cancel, &mut self.bad)?;
                self.cache.push_back((block, data));
            }
        }
        let (_, data) = self.cache.back().expect("block was just cached");
        let from = (absolute % BLOCK) as usize;
        let to = ((self.end - block * BLOCK) as usize).min(data.len());
        Ok(&data[from..to])
    }

    /// Copies up to `buf.len()` bytes and returns how many there were.
    pub fn read(&mut self, pos: u64, buf: &mut [u8]) -> Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            let chunk = self.chunk(pos.saturating_add(done as u64))?;
            if chunk.is_empty() {
                break;
            }
            let n = chunk.len().min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&chunk[..n]);
            done += n;
        }
        Ok(done)
    }

    /// The `len` bytes at `pos`, or fewer at the end.
    pub(crate) fn bytes(&mut self, pos: u64, len: u64) -> Result<Vec<u8>> {
        let len = len.min(self.len().saturating_sub(pos));
        let mut buf = vec![0; len as usize];
        self.read(pos, &mut buf)?;
        Ok(buf)
    }

    /// `None` if fewer than `N` bytes are left.
    pub fn array<const N: usize>(&mut self, pos: u64) -> Result<Option<[u8; N]>> {
        let mut buf = [0; N];
        Ok((self.read(pos, &mut buf)? == N).then_some(buf))
    }

    /// Position of the first `needle` that starts in `from..to`.
    pub fn find(&mut self, needle: &[u8], from: u64, to: u64) -> Result<Option<u64>> {
        let to = to.min(self.len());
        let mut pos = from;
        while pos < to {
            let chunk = self.chunk(pos)?;
            let len = chunk.len();
            let hit = memchr::memmem::find(chunk, needle);
            if let Some(i) = hit {
                let at = pos + i as u64;
                return Ok((at < to).then_some(at));
            }
            // The needle may straddle two chunks.
            let edge = len.saturating_sub(needle.len() - 1);
            let mut joined = vec![0; (len - edge) + needle.len() - 1];
            let n = self.read(pos + edge as u64, &mut joined)?;
            if let Some(i) = memchr::memmem::find(&joined[..n], needle) {
                let at = pos + (edge + i) as u64;
                return Ok((at < to).then_some(at));
            }
            pos += len as u64;
        }
        Ok(None)
    }

    pub(crate) fn has_bad_bytes(&self, offset: u64, len: u64) -> bool {
        self.bad
            .iter()
            .any(|b| b.offset < offset + len && offset < b.offset + b.len)
    }

    pub(crate) fn into_bad_ranges(mut self) -> Vec<BadRange> {
        // A block can be read again after leaving the cache.
        self.bad.sort_by_key(|b| b.offset);
        self.bad.dedup_by(|next, kept| {
            let touching = next.offset <= kept.offset + kept.len;
            if touching {
                kept.len = kept.len.max(next.offset + next.len - kept.offset);
            }
            touching
        });
        self.bad
    }
}
