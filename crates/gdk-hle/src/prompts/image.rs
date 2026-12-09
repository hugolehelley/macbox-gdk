// Ported from larp (https://github.com/larpcity/larp), GPL-3.0-or-later; see docs/provenance.md.
//! The mapped title image as the prompt hook sees it: its base, its code
//! sections, and the pointer slots in its data sections (after larp's
//! `larp_loader::LoadedImage` slot methods).

use std::ffi::c_void;

use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

/// `IMAGE_SCN_MEM_EXECUTE`.
const SECTION_EXECUTE: u32 = 0x2000_0000;

/// Why a slot or an address of the image was refused.
#[derive(Debug, thiserror::Error)]
pub enum SlotError {
    #[error("{rva:#x} is outside the image")]
    OutsideImage { rva: u32 },
    #[error("the pointer slot at {rva:#x} is not 8-byte aligned")]
    Misaligned { rva: u32 },
    #[error("the pointer slot at {rva:#x} is not in a data section")]
    NotData { rva: u32 },
    #[error("{rva:#x} is not in a code section")]
    NotCode { rva: u32 },
    #[error("the page of the slot at {rva:#x} could not be made writable: {error}")]
    Unwritable { rva: u32, error: std::io::Error },
}

/// A mapped image: where it starts, how large it is, and its sections as
/// `(rva, virtual size, characteristics)`.
pub struct LoadedImage {
    base: usize,
    size: u32,
    sections: Vec<(u32, u32, u32)>,
}

impl LoadedImage {
    /// The image mapped at `base`, `size` bytes, with `sections` as
    /// `(rva, virtual size, characteristics)`.
    pub fn new(base: usize, size: u32, sections: Vec<(u32, u32, u32)>) -> Self {
        Self { base, size, sections }
    }

    pub fn base(&self) -> usize {
        self.base
    }

    /// Whether `[rva, rva + len)` lies in one section, and that section is
    /// code; `None` when no section holds it.
    fn in_code(&self, rva: u32, len: u32) -> Option<bool> {
        let end = rva.checked_add(len)?;
        self.sections
            .iter()
            .find(|&&(start, size, _)| rva >= start && end <= start.saturating_add(size))
            .map(|&(_, _, flags)| flags & SECTION_EXECUTE != 0)
    }

    fn pointer_slot(&self, rva: u32) -> Result<*mut usize, SlotError> {
        if rva.checked_add(8).is_none_or(|end| end > self.size) {
            return Err(SlotError::OutsideImage { rva });
        }
        if rva % 8 != 0 {
            return Err(SlotError::Misaligned { rva });
        }
        if self.in_code(rva, 8) != Some(false) {
            return Err(SlotError::NotData { rva });
        }
        Ok((self.base + rva as usize) as *mut usize)
    }

    /// The address of the code at `rva`, in a code section.
    pub fn code_address(&self, rva: u32) -> Result<usize, SlotError> {
        if rva >= self.size {
            return Err(SlotError::OutsideImage { rva });
        }
        if self.in_code(rva, 1) != Some(true) {
            return Err(SlotError::NotCode { rva });
        }
        Ok(self.base + rva as usize)
    }

    /// The pointer in the slot at `rva`, read before a hook is placed there.
    ///
    /// # Safety
    /// No title thread runs yet, and the slot's page is readable.
    pub unsafe fn read_pointer(&self, rva: u32) -> Result<usize, SlotError> {
        let slot = self.pointer_slot(rva)?;
        // SAFETY: inside a data section of the image, aligned, per the caller readable.
        Ok(unsafe { slot.read_volatile() })
    }

    /// Puts `pointer` in the slot at `rva`, for a hook placed before the
    /// title runs.
    ///
    /// # Safety
    /// No title thread runs yet.
    pub unsafe fn write_pointer(&self, rva: u32, pointer: usize) -> Result<(), SlotError> {
        let slot = self.pointer_slot(rva)?;
        let mut old = 0;
        // SAFETY: the slot is inside the image.
        if unsafe { VirtualProtect(slot as *const c_void, 8, PAGE_READWRITE, &mut old) } == 0 {
            return Err(SlotError::Unwritable {
                rva,
                error: std::io::Error::last_os_error(),
            });
        }
        // SAFETY: inside the image, aligned, now writable.
        unsafe { slot.write_volatile(pointer) };
        let mut ignored = 0;
        // SAFETY: restoring the protection just changed.
        unsafe { VirtualProtect(slot as *const c_void, 8, old, &mut ignored) };
        Ok(())
    }
}
