//! `GuardedFlash` (#55): the one runtime flash writer, range-checked.
//!
//! Wraps the shared `esp_storage::FlashStorage` so that EVERY write is
//! validated against a deny-list of protected flash ranges before it touches
//! hardware, by one of two paths:
//!
//! - per write: the `embedded_storage::Storage::write` impl (config record,
//!   mesh OTA chunks, whatever a future caller computes) checks each write's
//!   span. A write that intersects a protected range is refused with
//!   [`FlashStorageError::OutOfBounds`] and a loud log line.
//! - per whole-partition grant: [`GuardedFlash::region`] (HTTP OTA image,
//!   otadata flips) checks the entire partition once before handing out a
//!   `FlashRegion` that cannot write outside it. A refused grant is an error
//!   and a loud log line.
//!
//! Neither path can reach a protected range; a write can never silently
//! corrupt the running image again.
//!
//! Protected at boot (see `main.rs`): the bootloader + partition-table region
//! (`0x0..0x9000`) and the app slot the CPU is actually executing from (MMU
//! probe via `PartitionTable::booted_partition`). If the booted slot cannot
//! be determined, BOTH app slots are protected — OTA then refuses on its own
//! booted-slot check anyway, and config/otadata writes still work.
//!
//! The span check is sector-rounded ([`WriteGuard::check_rmw`]):
//! esp-storage's `Storage::write` is a read-modify-write that unconditionally
//! ERASES every 4 KB sector it touches, so the true blast radius of a write
//! is its sector-aligned superset. The range math itself lives in the
//! host-tested `crates/flash-guard` (pure, no_std) — see its tests for the
//! exact #55 incident vectors.
//!
//! Deliberately NOT implemented on `GuardedFlash`: the `NorFlash`
//! erase/word-write traits. A raw erase is possible only through a granted
//! region (`f.region(entry)?.erase(..)`), and it is confined to that
//! partition, whose edges `check_partition` requires to be erase-unit
//! aligned, so the sector erase cannot spill outside it.
//!
//! Region writes (esp-bootloader-esp-idf 0.6 `FlashRegion`, used for OTA
//! images and otadata) go through [`GuardedFlash::region`], which grants a
//! whole partition only if `flash_guard::WriteGuard::check_partition`
//! clears it. A region cannot write outside its partition, so the grant
//! check is the whole guarantee.

use embedded_storage::{ReadStorage, Storage};
use esp_println::println;
use esp_storage::{FlashStorage, FlashStorageError};
use flash_guard::WriteGuard;

/// NOR flash erase unit (one sector) on the ESP32-C6.
const SECTOR_SIZE: u32 = 4096;
const _: () = assert!(SECTOR_SIZE == flash_guard::ERASE_UNIT);

/// The shared flash handle with a write deny-list. See module docs.
pub struct GuardedFlash {
    inner: FlashStorage<'static>,
    guard: WriteGuard,
}

impl GuardedFlash {
    /// Wrap `inner`, refusing writes that intersect `guard`'s ranges.
    pub fn new(inner: FlashStorage<'static>, guard: WriteGuard) -> Self {
        Self { inner, guard }
    }

    /// Read the partition table through the shared handle (read-only, so no
    /// guard check). esp-bootloader-esp-idf 0.6 needs the concrete
    /// `FlashStorage`, which only this module may touch.
    pub fn read_partition_table<'b>(
        &mut self,
        buf: &'b mut [u8],
    ) -> Result<esp_bootloader_esp_idf::partitions::PartitionTable<'b>, esp_bootloader_esp_idf::partitions::Error>
    {
        esp_bootloader_esp_idf::partitions::read_partition_table(&mut self.inner, buf)
    }

    /// Grant a writable view of one whole partition, or refuse it (#55).
    ///
    /// A `FlashRegion` confines every write and erase to its partition
    /// (esp-bootloader-esp-idf `partitions.rs` `in_range`), so checking the
    /// whole partition once here is the same guarantee as the per-write
    /// check `Storage::write` makes: nothing handed out can reach the
    /// booted slot or the bootloader/partition-table region.
    pub fn region(
        &mut self,
        entry: esp_bootloader_esp_idf::partitions::PartitionEntry,
    ) -> Result<esp_bootloader_esp_idf::partitions::FlashRegion<'_, 'static>, flash_guard::PartitionRefusal>
    {
        if let Err(r) = self.guard.check_partition(entry.offset(), entry.len()) {
            println!(
                "[FLASH-GUARD] REFUSED region grant {:#x}+{:#x}: {:?}",
                entry.offset(),
                entry.len(),
                r
            );
            return Err(r);
        }
        Ok(entry.as_flash_region(&mut self.inner))
    }
}

impl ReadStorage for GuardedFlash {
    type Error = FlashStorageError;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.inner.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        self.inner.capacity()
    }
}

impl Storage for GuardedFlash {
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if let Err(v) = self.guard.check_rmw(offset, bytes.len() as u32, SECTOR_SIZE) {
            // Refuse + log, never panic: a panicking guard would turn a
            // refused write into a reboot loop of its own. The caller's
            // error path names the operation that was refused.
            println!(
                "[FLASH-GUARD] REFUSED write {:#x}+{:#x} - erase footprint hits protected {:#x}..{:#x} (#55)",
                v.offset, v.len, v.range_start, v.range_end
            );
            return Err(FlashStorageError::OutOfBounds);
        }
        self.inner.write(offset, bytes)
    }
}
