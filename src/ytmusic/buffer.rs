pub(super) struct RingBufferState {
    pub(super) buf: Vec<u8>,
    pub(super) head: usize,
    pub(super) len: usize,
    pub(super) buffer_start_offset: u64,
    pub(super) read_offset: u64,
    pub(super) total_len: Option<u64>,
    pub(super) eof: bool,
    pub(super) error: Option<String>,
    pub(super) generation: u64,
    pub(super) closed: bool,

    pub(super) sequential: bool,
}

impl RingBufferState {
    pub(super) fn new(capacity: usize, total_len: Option<u64>) -> Self {
        Self {
            buf: vec![0u8; capacity],
            head: 0,
            len: 0,
            buffer_start_offset: 0,
            read_offset: 0,
            total_len,
            eof: false,
            error: None,
            generation: 0,
            closed: false,
            sequential: false,
        }
    }

    #[inline]
    pub(super) fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub(super) fn buffer_end_offset(&self) -> u64 {
        self.buffer_start_offset + self.len as u64
    }

    #[inline]
    pub(super) fn unread_bytes(&self) -> usize {
        self.buffer_end_offset().saturating_sub(self.read_offset) as usize
    }

    #[inline]
    pub(super) fn compute_buffered_fraction(&self) -> f32 {
        if let Some(total) = self.total_len.filter(|&t| t > 0) {
            (self.buffer_end_offset() as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            (self.unread_bytes() as f32 / self.capacity().max(1) as f32).clamp(0.0, 1.0)
        }
    }

    pub(super) fn push_bytes(&mut self, data: &[u8]) {
        let cap = self.capacity();
        if cap == 0 || data.is_empty() {
            return;
        }
        debug_assert!(data.len() <= cap - self.unread_bytes());

        let old_len = self.len;
        let new_len = old_len + data.len();
        if new_len > cap {
            let overflow = new_len - cap;
            self.head = (self.head + overflow) % cap;
            self.buffer_start_offset += overflow as u64;
            self.len = cap;
            let write_idx = (self.head + (cap - data.len())) % cap;
            self.copy_in(write_idx, data);
        } else {
            let write_idx = (self.head + old_len) % cap;
            self.len = new_len;
            self.copy_in(write_idx, data);
        }
    }

    pub(super) fn copy_in(&mut self, start_idx: usize, data: &[u8]) {
        let cap = self.capacity();
        let first = (cap - start_idx).min(data.len());
        self.buf[start_idx..start_idx + first].copy_from_slice(&data[..first]);
        if first < data.len() {
            let rem = data.len() - first;
            self.buf[..rem].copy_from_slice(&data[first..]);
        }
    }

    pub(super) fn read_available(&mut self, out: &mut [u8]) -> usize {
        let avail = self.unread_bytes();
        let to_copy = out.len().min(avail);
        if to_copy == 0 {
            return 0;
        }

        let cap = self.capacity();
        let rel = (self.read_offset - self.buffer_start_offset) as usize;
        let start_idx = (self.head + rel) % cap;
        let first = (cap - start_idx).min(to_copy);
        out[..first].copy_from_slice(&self.buf[start_idx..start_idx + first]);
        if first < to_copy {
            let rem = to_copy - first;
            out[first..to_copy].copy_from_slice(&self.buf[..rem]);
        }
        self.read_offset += to_copy as u64;
        to_copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_wrap_and_in_buffer_seek() {
        let mut rb = RingBufferState::new(16, Some(24));
        rb.push_bytes(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(rb.unread_bytes(), 10);

        let mut out = [0u8; 6];
        assert_eq!(rb.read_available(&mut out), 6);
        assert_eq!(out, [0, 1, 2, 3, 4, 5]);
        assert_eq!(rb.read_offset, 6);

        rb.push_bytes(&[10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
        assert_eq!(rb.buffer_start_offset, 4);
        assert_eq!(rb.buffer_end_offset(), 20);
        assert_eq!(rb.unread_bytes(), 14);

        let mut out2 = [0u8; 14];
        assert_eq!(rb.read_available(&mut out2), 14);
        assert_eq!(out2, [6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
    }
}
