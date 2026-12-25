use std::num::NonZeroU32;

/// A `u32` other than [`u32::MAX`]. Stored internally as `value + 1` so that
/// `Option<NonMaxU32>` is the same size as `u32` while preserving numeric ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NonMaxU32(NonZeroU32);

const _: () = assert!(std::mem::size_of::<NonMaxU32>() == 4);

impl NonMaxU32 {
    /// `value`, unless it's [`u32::MAX`]
    #[inline]
    pub const fn new(value: u32) -> Option<Self> {
        match NonZeroU32::new(value.wrapping_add(1)) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    #[inline]
    pub const fn get(self) -> u32 {
        self.0.get() - 1
    }
}

#[cfg(test)]
mod tests {
    use super::NonMaxU32;

    #[test]
    fn test_non_max_u32() {
        assert_eq!(NonMaxU32::new(u32::MAX), None);

        let a = NonMaxU32::new(0).unwrap();
        let b = NonMaxU32::new(42).unwrap();
        let c = NonMaxU32::new(u32::MAX - 1).unwrap();
        assert_eq!(a.get(), 0);
        assert_eq!(b.get(), 42);
        assert_eq!(c.get(), u32::MAX - 1);
        assert!(a < b && b < c);
    }
}
