//! The remote helper and local command backends use the same byte retention
//! rules. Reaching the limit never stops the caller from draining the pipe.
use std::collections::VecDeque;

#[derive(Default)]
pub struct BoundedOutput {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    tail_limit: usize,
    total: u64,
}

impl BoundedOutput {
    /// A shared remaining budget lets the two local pipes and subsequent
    /// scripts consume one quota. Return the size of the append-only log prefix.
    pub fn push(&mut self, bytes: &[u8], remaining: &mut usize) -> usize {
        let keep = bytes.len().min(*remaining);
        *remaining -= keep;
        self.head.extend_from_slice(&bytes[..keep]);
        self.total = self.total.saturating_add(bytes.len() as u64);
        if keep == bytes.len() {
            return keep;
        }
        // On the first overflow retain 40% of the body at the front and
        // roll the other 60% at the back. Tiny budgets keep a plain prefix.
        if self.tail_limit == 0 && self.head.len() >= 256 {
            let body = self.head.len() - 64; // Reserve room for the omission marker.
            let head_limit = body * 2 / 5;
            self.tail_limit = body - head_limit;
            self.tail
                .extend(&self.head[self.head.len() - self.tail_limit..]);
            self.head.truncate(head_limit);
        }
        let extra = &bytes[keep..];
        let n = extra.len().min(self.tail_limit);
        self.tail.drain(..n);
        self.tail.extend(&extra[extra.len() - n..]);
        keep
    }

    pub fn finish(mut self) -> (Vec<u8>, bool) {
        if self.tail_limit == 0 {
            let truncated = self.total > self.head.len() as u64;
            return (self.head, truncated);
        }
        // Preserve Windows BOM-encoded logs, including a surrogate pair that
        // crosses either cut. Inserting ASCII here would corrupt the tail.
        if matches!(self.head.as_slice(), [0xff, 0xfe, ..] | [0xfe, 0xff, ..]) {
            let little = self.head[0] == 0xff;
            let high = usize::from(little);
            self.head.truncate(self.head.len() & !1);
            if self.head[self.head.len() - 2 + high] & 0xfc == 0xd8 {
                self.head.truncate(self.head.len() - 2);
            }
            let mut skip = ((self.total - self.tail.len() as u64) & 1) as usize;
            if self.tail[skip + high] & 0xfc == 0xdc {
                skip += 2;
            }
            let omitted = self.total - (self.head.len() + self.tail.len() - skip) as u64;
            for unit in format!("\n[…{omitted} B…]\n").encode_utf16() {
                self.head.extend(if little {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                });
            }
            self.head.extend(self.tail.into_iter().skip(skip));
            return (self.head, true);
        }
        // Do not split UTF-8 across the gap. Invalid bytes elsewhere in the
        // stream must not cause a valid prefix to be dropped.
        let trailing = self
            .head
            .iter()
            .rev()
            .take(3)
            .take_while(|&&b| b & 0xc0 == 0x80)
            .count();
        let start = self.head.len().saturating_sub(trailing + 1);
        if let Err(err) = std::str::from_utf8(&self.head[start..])
            && err.error_len().is_none()
        {
            self.head.truncate(start + err.valid_up_to());
        }
        let skip = self
            .tail
            .iter()
            .take(3)
            .take_while(|&&b| b & 0xc0 == 0x80)
            .count();
        let omitted = self.total - (self.head.len() + self.tail.len() - skip) as u64;
        self.head
            .extend_from_slice(format!("\n... [{omitted} bytes omitted] ...\n").as_bytes());
        self.head.extend(self.tail.into_iter().skip(skip));
        (self.head, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_output_keeps_bom_and_decodable_tail_at_odd_limits() {
        for little in [true, false] {
            let input: Vec<_> = format!("\u{feff}开头{}尾部错误", "📁".repeat(1024))
                .encode_utf16()
                .flat_map(|u| {
                    if little {
                        u.to_le_bytes()
                    } else {
                        u.to_be_bytes()
                    }
                })
                .collect();
            for limit in 511..519 {
                let mut output = BoundedOutput::default();
                let mut remaining = limit;
                for chunk in input.chunks(51) {
                    output.push(chunk, &mut remaining);
                }
                let (bytes, clipped) = output.finish();
                assert!(clipped && bytes.len() <= limit && bytes.len() % 2 == 0);
                let units: Vec<_> = bytes
                    .chunks_exact(2)
                    .map(|p| {
                        if little {
                            u16::from_le_bytes([p[0], p[1]])
                        } else {
                            u16::from_be_bytes([p[0], p[1]])
                        }
                    })
                    .collect();
                let text = String::from_utf16(&units).unwrap();
                assert!(text.starts_with("\u{feff}开头") && text.ends_with("尾部错误"));
            }
        }
    }

    #[test]
    fn pipes_share_budget_and_continue_rolling_after_exhaustion() {
        let mut remaining = 514;
        let mut out = BoundedOutput::default();
        let mut err = BoundedOutput::default();
        assert_eq!(err.push(b"ok", &mut remaining), 2);
        let mut bytes = "开头".as_bytes().to_vec();
        bytes.extend_from_slice("中".repeat(10_000).as_bytes());
        bytes.extend_from_slice("结束".as_bytes());
        for part in bytes.chunks(67) {
            out.push(part, &mut remaining);
        }
        assert_eq!(remaining, 0);
        assert_eq!(err.finish(), (b"ok".to_vec(), false));
        let (captured, truncated) = out.finish();
        assert!(truncated && captured.len() <= 512);
        let text = std::str::from_utf8(&captured).unwrap();
        assert!(text.starts_with("开头") && text.ends_with("结束"));
        assert!(text.contains("bytes omitted"));
    }
}
