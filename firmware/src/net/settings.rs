//! The network settings, kept in the first sector of the `nvs` partition. The layout of the record
//! is in `irdra_core::net::settings`; nothing else uses that partition, so ESP-IDF's format does not matter.
//!
//! Erasing a sector stops the whole chip for some tens of milliseconds, the transmitter's next
//! frame included: settings are only written from the console.

use esp_bootloader_esp_idf::partitions::{self, DataPartitionSubType, FlashRegion, PartitionType};
use esp_hal::peripherals::FLASH;
use esp_storage::FlashStorage;
use irdra_core::net::settings::{RECORD_LEN, Settings};
use log::{error, warn};

#[derive(Debug)]
pub enum StoreError {
    Flash(partitions::Error),
    /// The partition table has no `nvs` partition.
    NoPartition,
    /// What was read back is not what was written.
    Verify,
}

impl From<partitions::Error> for StoreError {
    fn from(e: partitions::Error) -> Self {
        Self::Flash(e)
    }
}

/// The record in RAM: aligned, or esp-storage copies it through 4 KiB of stack.
#[repr(align(4))]
struct Record([u8; RECORD_LEN]);

pub struct Store {
    flash: FlashStorage<'static>,
    /// The settings in flash, applied at the next boot.
    saved: Settings,
}

impl Store {
    /// Reads the settings. A board never set up, or whose settings cannot be read, has the
    /// defaults, so that it is still on the network.
    pub fn open(flash: FLASH<'static>) -> Self {
        let mut flash = FlashStorage::new(flash);
        let saved = read(&mut flash).unwrap_or_else(|e| {
            error!("network settings not read, using the defaults: {e:?}");
            None
        });
        Self { flash, saved: saved.unwrap_or_default() }
    }

    pub fn saved(&self) -> &Settings {
        &self.saved
    }

    pub fn save(&mut self, settings: Settings) -> Result<(), StoreError> {
        let record = Record(settings.to_record());
        with_partition(&mut self.flash, |nvs| {
            nvs.erase(0, FlashStorage::SECTOR_SIZE)?;
            nvs.write(0, &record.0)?;
            Ok(())
        })?;
        if read(&mut self.flash)?.as_ref() != Some(&settings) {
            return Err(StoreError::Verify);
        }
        self.saved = settings;
        Ok(())
    }
}

fn read(flash: &mut FlashStorage<'static>) -> Result<Option<Settings>, StoreError> {
    let mut record = Record([0; RECORD_LEN]);
    with_partition(flash, |nvs| Ok(nvs.read(0, &mut record.0)?))?;
    Ok(Settings::from_record(&record.0).unwrap_or_else(|_| {
        warn!("no valid network settings in flash, using the defaults");
        None
    }))
}

#[expect(
    clippy::large_stack_frames,
    reason = "the partition table takes 3 KiB, for the time of a search at boot or from the console, \
    when tens of KiB of stack are free"
)]
#[inline(never)]
fn with_partition<R>(
    flash: &mut FlashStorage<'static>,
    f: impl FnOnce(&mut FlashRegion<'_, 'static>) -> Result<R, StoreError>,
) -> Result<R, StoreError> {
    #[repr(align(4))]
    struct Table([u8; partitions::PARTITION_TABLE_MAX_LEN]);
    let mut table = Table([0; partitions::PARTITION_TABLE_MAX_LEN]);
    let nvs = partitions::read_partition_table(flash, &mut table.0)?
        .find_partition(PartitionType::Data(DataPartitionSubType::Nvs))?
        .ok_or(StoreError::NoPartition)?;
    f(&mut nvs.as_flash_region(flash))
}
