//! Every access, including a single byte, uses the same aligned atomic word.
//! Never form a byte slice over live storage.
use crate::{MmapError, Result, trusted::Region};
use std::sync::atomic::{AtomicU64, Ordering};

/// Live shared file storage. Views borrow the mapping and cannot survive growth.
/// Offsets are in bytes. Integer values use native byte order.
///
/// All participants must use aligned 64-bit atomic accesses to the backing
/// words. Narrow stores use masked read-modify-write operations. Copying a
/// range is not a transaction. Use a separate word for publication.
/// Coordinate every mapping and descriptor, including padding and any
/// future growth. Linux size seals do not enforce the access protocol.
pub struct SharedMmap(pub(crate) Region);

pub(crate) fn invalid(message: &str) -> MmapError {
    MmapError::InvalidConfiguration(message.into())
}

fn checked(base: usize, len: usize, offset: usize, count: usize, width: usize) -> Result<usize> {
    let end = count.checked_mul(width).and_then(|n| offset.checked_add(n));
    if end.is_none_or(|n| n > len) {
        return Err(MmapError::SliceOutOfBounds {
            start: offset,
            end: end.unwrap_or(usize::MAX),
            len,
        });
    }
    let address = base
        .checked_add(offset)
        .ok_or_else(|| invalid("address overflow"))?;
    if !address.is_multiple_of(width) {
        return Err(MmapError::InvalidViewAlignment {
            address,
            alignment: width,
        });
    }
    Ok(address)
}

#[derive(Clone, Copy)]
struct Field<'a> {
    word: &'a AtomicU64,
    shift: u32,
    mask: u64,
}
impl<'a> Field<'a> {
    fn new(word: &'a AtomicU64, byte: usize, width: usize) -> Self {
        debug_assert!(width > 0 && byte + width <= 8);
        let start = if cfg!(target_endian = "little") {
            byte
        } else {
            8 - byte - width
        };
        Self {
            word,
            shift: (start * 8) as u32,
            mask: u64::MAX >> (64 - width * 8),
        }
    }
    fn extract(self, bits: u64) -> u64 {
        (bits >> self.shift) & self.mask
    }
    fn update(
        self,
        order: Ordering,
        change: impl Fn(u64) -> Option<u64>,
    ) -> std::result::Result<u64, u64> {
        let failure = match order {
            Ordering::Release => Ordering::Relaxed,
            Ordering::AcqRel => Ordering::Acquire,
            other => other,
        };
        let mut old = self.word.load(failure);
        loop {
            let value = self.extract(old);
            let Some(new) = change(value) else {
                return Err(value);
            };
            let next = (old & !(self.mask << self.shift)) | ((new & self.mask) << self.shift);
            match self.word.compare_exchange_weak(old, next, order, failure) {
                Ok(_) => return Ok(value),
                Err(actual) => old = actual,
            }
        }
    }
}

macro_rules! view {
    ($name:ident,$ty:ty) => {
        /// A native-endian field in an aligned shared atomic word.
        #[derive(Clone, Copy)]
        pub struct $name<'a>(Field<'a>);
        impl $name<'_> {
            /// Load with the same ordering rules as a standard atomic load.
            pub fn load(&self, order: Ordering) -> $ty {
                self.0.extract(self.0.word.load(order)) as $ty
            }
            /// Store without overwriting adjacent fields.
            pub fn store(&self, value: $ty, order: Ordering) {
                assert!(
                    !matches!(order, Ordering::Acquire | Ordering::AcqRel),
                    "invalid store ordering"
                );
                if self.0.mask == u64::MAX {
                    self.0.word.store(u64::from(value), order);
                } else {
                    let _ = self.0.update(order, |_| Some(u64::from(value)));
                }
            }
            /// Add with wrapping arithmetic and return the previous field value.
            pub fn fetch_add(&self, value: $ty, order: Ordering) -> $ty {
                self.0
                    .update(order, |old| Some(old.wrapping_add(u64::from(value))))
                    .expect("unconditional update") as $ty
            }
            /// Replace a matching field. Failure uses the load part of the requested ordering.
            pub fn compare_exchange(
                &self,
                current: $ty,
                new: $ty,
                order: Ordering,
            ) -> std::result::Result<$ty, $ty> {
                self.0
                    .update(order, |old| {
                        (old == u64::from(current)).then_some(u64::from(new))
                    })
                    .map(|v| v as $ty)
                    .map_err(|v| v as $ty)
            }
        }
    };
}
view!(AtomicU8View, u8);
view!(AtomicU32View, u32);
view!(AtomicU64View, u64);

/// A checked sequence of atomic words. No byte or mixed-width references escape.
pub struct AtomicU64Slice<'a> {
    map: &'a SharedMmap,
    offset: usize,
    count: usize,
}
impl<'a> AtomicU64Slice<'a> {
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn get(&self, index: usize) -> Option<AtomicU64View<'a>> {
        (index < self.count).then(|| AtomicU64View(self.map.field(self.offset + index * 8, 8)))
    }
}

impl SharedMmap {
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn check(&self, offset: usize, count: usize, width: usize) -> Result<()> {
        checked(self.0.address(), self.len(), offset, count, width).map(|_| ())
    }
    fn field(&self, offset: usize, width: usize) -> Field<'_> {
        Field::new(self.0.word(offset), (self.0.address() + offset) % 8, width)
    }
    pub fn atomic_u8(&self, offset: usize) -> Result<AtomicU8View<'_>> {
        self.check(offset, 1, 1)?;
        Ok(AtomicU8View(self.field(offset, 1)))
    }
    pub fn atomic_u32(&self, offset: usize) -> Result<AtomicU32View<'_>> {
        self.check(offset, 1, 4)?;
        Ok(AtomicU32View(self.field(offset, 4)))
    }
    pub fn atomic_u64(&self, offset: usize) -> Result<AtomicU64View<'_>> {
        self.check(offset, 1, 8)?;
        Ok(AtomicU64View(self.field(offset, 8)))
    }
    /// The offset is in bytes and count is in words.
    pub fn atomic_u64_slice(&self, offset: usize, count: usize) -> Result<AtomicU64Slice<'_>> {
        self.check(offset, count, 8)?;
        Ok(AtomicU64Slice {
            map: self,
            offset,
            count,
        })
    }
    /// Copy with acquire loads, one aligned word at a time.
    pub fn read_into(&self, offset: usize, dst: &mut [u8]) -> Result<()> {
        self.check(offset, dst.len(), 1)?;
        copy_out(self.0.address(), offset, dst, |at| self.0.word(at));
        Ok(())
    }
    /// Copy with release stores or masked updates. Validate the entire range first.
    pub fn write_from(&self, offset: usize, src: &[u8]) -> Result<()> {
        self.check(offset, src.len(), 1)?;
        copy_in(self.0.address(), offset, src, |at| self.0.word(at));
        Ok(())
    }
}

fn copy_out<'a>(base: usize, offset: usize, dst: &mut [u8], word: impl Fn(usize) -> &'a AtomicU64) {
    let mut pos = 0;
    while pos < dst.len() {
        let at = offset + pos;
        let start = (base + at) % 8;
        let n = (8 - start).min(dst.len() - pos);
        let bytes = word(at).load(Ordering::Acquire).to_ne_bytes();
        dst[pos..pos + n].copy_from_slice(&bytes[start..start + n]);
        pos += n;
    }
}
fn copy_in<'a>(base: usize, offset: usize, src: &[u8], word: impl Fn(usize) -> &'a AtomicU64) {
    let mut pos = 0;
    while pos < src.len() {
        let at = offset + pos;
        let start = (base + at) % 8;
        let n = (8 - start).min(src.len() - pos);
        let mut bytes = [0; 8];
        bytes[start..start + n].copy_from_slice(&src[pos..pos + n]);
        let bits = u64::from_ne_bytes(bytes);
        let field = Field::new(word(at), start, n);
        if n == 8 {
            field.word.store(bits, Ordering::Release);
        } else {
            let _ = field.update(Ordering::Release, |_| Some(field.extract(bits)));
        }
        pos += n;
    }
}

#[cfg(test)]
mod view_tests {
    use super::*;
    #[test]
    fn copies_cross_words_without_changing_padding() {
        let words = [const { AtomicU64::new(u64::MAX) }; 4];
        let word = |at: usize| &words[at / 8];
        for offset in 0..8 {
            for w in &words {
                w.store(u64::MAX, Ordering::Relaxed);
            }
            let input = *b"two partial words";
            copy_in(0, offset, &input, word);
            let mut actual = [0; 32];
            copy_out(0, 0, &mut actual, word);
            let mut expected = [255; 32];
            expected[offset..offset + input.len()].copy_from_slice(&input);
            assert_eq!(actual, expected);
            let mut read = [0; 17];
            copy_out(0, offset, &mut read, word);
            assert_eq!(read, input);
        }
    }

    #[test]
    fn overlapping_views_keep_neighbors() {
        let word = AtomicU64::new(u64::MAX);
        let byte = AtomicU8View(Field::new(&word, 3, 1));
        let low = AtomicU32View(Field::new(&word, 0, 4));
        assert_eq!(byte.fetch_add(1, Ordering::AcqRel), 255);
        assert_eq!(
            low.load(Ordering::Acquire).to_ne_bytes(),
            [255, 255, 255, 0]
        );
        assert_eq!(byte.compare_exchange(1, 9, Ordering::SeqCst), Err(0));
        assert_eq!(byte.compare_exchange(0, 9, Ordering::SeqCst), Ok(0));
        assert_eq!(
            word.load(Ordering::Relaxed).to_ne_bytes(),
            [255, 255, 255, 9, 255, 255, 255, 255]
        );
        for base in 0..8 {
            for width in [1, 4, 8] {
                for offset in [0, 1, 4, 7, 8, 16, usize::MAX] {
                    assert_eq!(
                        checked(base, 16, offset, 1, width).is_ok(),
                        offset <= 16 - width && (base + offset) % width == 0
                    );
                }
            }
        }
    }
    #[cfg(not(miri))]
    proptest::proptest! {
        #[test]
        fn bounds_and_alignment(base in 0_usize..8, len in 0_usize..1024,
            offset in proptest::prop_oneof![0_usize..1100,proptest::num::usize::ANY],
            count in proptest::prop_oneof![0_usize..128,proptest::num::usize::ANY],
            index in 0_usize..3) {
            let width=[1,4,8][index];
            let valid=offset<=len && count<=(len-offset)/width && (base+offset).is_multiple_of(width);
            proptest::prop_assert_eq!(checked(base,len,offset,count,width).is_ok(),valid);
        }
    }
}
