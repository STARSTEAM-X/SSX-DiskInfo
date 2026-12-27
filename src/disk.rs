//! Reads drive identity and S.M.A.R.T. data through Windows storage IOCTLs. Nothing here writes to a drive.
#![allow(non_upper_case_globals)] // Win32 constant names in patterns

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;

use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::Storage::IscsiDisc::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Unknown,
    Good,
    Caution,
    Bad,
}

#[derive(Debug)]
pub struct Attribute {
    pub id: u8,
    pub name: &'static str,
    /// Current, worst and threshold. NVMe has no such values.
    pub normalized: Option<[u8; 3]>,
    pub raw: u128,
    pub health: Health,
}

#[derive(Debug)]
pub struct Smart {
    pub health: Health,
    pub life_percent: Option<u8>,
    pub temperature: Option<i32>,
    pub warning_temperature: i32,
    pub power_on_hours: Option<u128>,
    pub power_on_count: Option<u128>,
    pub bytes_read: Option<u128>,
    pub bytes_written: Option<u128>,
    pub attributes: Vec<Attribute>,
}

#[derive(Debug)]
pub struct Disk {
    pub number: u32,
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub interface: &'static str,
    pub rotation: Option<String>,
    pub size: u64,
    pub letters: String,
    /// Free and total bytes of the volumes on this drive.
    pub space: Option<(u64, u64)>,
    /// `ErrorKind::Unsupported` means that the drive has no S.M.A.R.T. data.
    pub smart: io::Result<Smart>,
}

pub fn scan() -> Vec<Disk> {
    let letters = drive_letters();
    // Numbers can have gaps after a drive is unplugged, so probe a fixed range.
    (0..64).filter_map(|number| read_disk(number, &letters)).collect()
}

fn read_disk(number: u32, letters: &[(u32, char)]) -> Option<Disk> {
    let path = format!(r"\\.\PhysicalDrive{number}");
    let file = open(&path, 0).ok()?;
    // Fails for card readers without a card.
    let geometry = ioctl(&file, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], 256).ok()?;
    let size = uint(&geometry[24..32]) as u64;

    // STORAGE_PROPERTY_QUERY { StorageDeviceProperty, PropertyStandardQuery } is all zeros.
    let device = ioctl(&file, IOCTL_STORAGE_QUERY_PROPERTY, &[0; 12], 1024).ok()?;
    let bus = u32_at(&device, 28) as STORAGE_BUS_TYPE;

    let letters: Vec<char> =
        letters.iter().filter(|(n, _)| *n == number).map(|(_, letter)| *letter).collect();
    let mut disk = Disk {
        number,
        model: descriptor_text(&device, 16),
        serial: descriptor_text(&device, 24),
        firmware: descriptor_text(&device, 20),
        interface: bus_name(bus),
        rotation: None,
        size,
        letters: letters.iter().map(|letter| format!("{letter}:")).collect::<Vec<_>>().join(" "),
        space: space(&letters),
        smart: Err(io::ErrorKind::Unsupported.into()),
    };
    // Pass-through needs a read/write handle, which Windows only gives to administrators.
    let pass_through = || open(&path, FILE_GENERIC_READ | FILE_GENERIC_WRITE);
    let read_sata = |disk: &mut Disk| {
        let file = pass_through()?;
        read_ata(disk, |registers| ata_read(&file, registers))
    };
    disk.smart = match bus {
        BusTypeNvme => read_nvme(&file, &mut disk),
        BusTypeAta | BusTypeSata => read_sata(&mut disk),
        BusTypeRAID => read_nvme(&file, &mut disk).or_else(|_| read_sata(&mut disk)),
        // shortcut: SATA drives only, NVMe enclosures need vendor commands (ASMedia, Realtek, JMicron) when one must be read.
        BusTypeUsb => pass_through()
            .and_then(|file| read_ata(&mut disk, |registers| sat_read(&file, registers))),
        _ => Err(io::Error::other("this app does not support this type of drive yet")),
    };
    Some(disk)
}

fn space(letters: &[char]) -> Option<(u64, u64)> {
    let volumes = letters.iter().filter_map(|letter| {
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
        let (mut free, mut total) = (0, 0);
        // Fails for a volume that is not formatted or is locked by BitLocker.
        let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), null_mut(), &mut total, &mut free) };
        (ok != 0).then_some((free, total))
    });
    volumes.reduce(|a, b| (a.0 + b.0, a.1 + b.1)).filter(|(_, total)| *total > 0)
}

fn drive_letters() -> Vec<(u32, char)> {
    let mask = unsafe { GetLogicalDrives() };
    ('A'..='Z')
        .enumerate()
        .filter(|(bit, _)| mask & (1 << bit) != 0)
        .filter_map(|(_, letter)| {
            let volume = open(&format!(r"\\.\{letter}:"), 0).ok()?;
            let id = ioctl(&volume, IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], 12).ok()?;
            // Optical drives have their own numbering that overlaps with disks.
            (u32_at(&id, 0) == FILE_DEVICE_DISK).then(|| (u32_at(&id, 4), letter))
        })
        .collect()
}

// ---------------------------------------------------------------- NVMe

fn read_nvme(file: &File, disk: &mut Disk) -> io::Result<Smart> {
    // Windows reports an EUI-64 as the serial number, the real one is in Identify Controller.
    let identify = nvme_query(file, NVMeDataTypeIdentify, 1, 4096)?;
    let log = nvme_query(file, NVMeDataTypeLogPage, 2, 512)?;
    disk.serial = text(&identify[4..24]);
    disk.model = text(&identify[24..64]);
    disk.firmware = text(&identify[64..72]);
    let warning_kelvin = uint(&identify[266..268]) as i32;
    Ok(parse_nvme(&log, warning_kelvin))
}

fn nvme_query(file: &File, data_type: i32, request: u32, len: u32) -> io::Result<Vec<u8>> {
    const HEADER: usize = 8;
    const SPECIFIC: usize = size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>();
    // STORAGE_PROPERTY_QUERY header, then STORAGE_PROTOCOL_SPECIFIC_DATA.
    let mut query: Vec<u8> = [
        StorageDeviceProtocolSpecificProperty as u32,
        PropertyStandardQuery as u32,
        ProtocolTypeNvme as u32,
        data_type as u32,
        request,
        0,
        SPECIFIC as u32,
        len,
    ]
    .iter()
    .flat_map(|v| v.to_le_bytes())
    .collect();
    query.resize(HEADER + SPECIFIC + len as usize, 0);
    let mut out = ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &query, query.len())?;
    Ok(out.split_off(HEADER + SPECIFIC))
}

fn parse_nvme(log: &[u8], warning_kelvin: i32) -> Smart {
    #[rustfmt::skip]
    const FIELDS: [(u8, &str, usize, usize); 15] = [
        (0x01, "Critical Warning", 0, 1),
        (0x02, "Composite Temperature (K)", 1, 2),
        (0x03, "Available Spare (%)", 3, 1),
        (0x04, "Available Spare Threshold (%)", 4, 1),
        (0x05, "Percentage Used (%)", 5, 1),
        (0x06, "Data Units Read", 32, 16),
        (0x07, "Data Units Written", 48, 16),
        (0x08, "Host Read Commands", 64, 16),
        (0x09, "Host Write Commands", 80, 16),
        (0x0A, "Controller Busy Time (min)", 96, 16),
        (0x0B, "Power Cycles", 112, 16),
        (0x0C, "Power On Hours", 128, 16),
        (0x0D, "Unsafe Shutdowns", 144, 16),
        (0x0E, "Media and Data Integrity Errors", 160, 16),
        (0x0F, "Number of Error Information Log Entries", 176, 16),
    ];
    const TEMPERATURE_BIT: u8 = 1 << 1;
    const DATA_UNIT: u128 = 512 * 1000;

    let (warning, spare, spare_threshold) = (log[0], log[3], log[4]);
    let life = 100 - log[5].min(100);
    let grade = |id| match id {
        0x01 if warning & !TEMPERATURE_BIT != 0 => Health::Bad,
        0x01 if warning != 0 => Health::Caution,
        0x03 if spare < spare_threshold => Health::Bad,
        0x03 if spare == spare_threshold && spare < 100 => Health::Caution,
        0x05 if life <= 10 => Health::Caution,
        _ => Health::Good,
    };
    let attributes: Vec<_> = FIELDS
        .iter()
        .map(|&(id, name, offset, len)| Attribute {
            id,
            name,
            normalized: None,
            raw: uint(&log[offset..offset + len]),
            health: grade(id),
        })
        .collect();
    let raw = |id: u8| Some(attributes[id as usize - 1].raw);
    let kelvin = uint(&log[1..3]) as i32;

    Smart {
        health: worst(&attributes),
        life_percent: Some(life),
        temperature: (kelvin != 0).then_some(kelvin - 273),
        warning_temperature: if warning_kelvin != 0 { warning_kelvin - 273 } else { 60 },
        power_on_hours: raw(0x0C),
        power_on_count: raw(0x0B),
        bytes_read: raw(0x06).map(|units| units * DATA_UNIT),
        bytes_written: raw(0x07).map(|units| units * DATA_UNIT),
        attributes,
    }
}

// ---------------------------------------------------------------- ATA / SATA

/// Task file in ATA_PASS_THROUGH_EX order: feature, sector count, LBA low, mid, high, device, command, reserved.
type Registers = [u8; 8];

const IDENTIFY: Registers = [0, 1, 0, 0, 0, 0xA0, 0xEC, 0];
const SMART_DATA: Registers = smart_command(0xD0, 1, 0);
const SMART_THRESHOLDS: Registers = smart_command(0xD1, 1, 0);
/// Pages 0 to 7 of the Device Statistics log (address 4).
const DEVICE_STATISTICS: Registers = smart_command(0xD5, 8, 4);

const fn smart_command(feature: u8, sectors: u8, lba_low: u8) -> Registers {
    [feature, sectors, lba_low, 0x4F, 0xC2, 0xA0, 0xB0, 0]
}

fn read_ata(disk: &mut Disk, read: impl Fn(Registers) -> io::Result<Vec<u8>>) -> io::Result<Smart> {
    let identify = read(IDENTIFY)?;
    let model = ata_text(&identify[54..94]);
    if model.is_empty() {
        // Some USB adapters report success for commands they ignore.
        return Err(no_smart());
    }
    disk.model = model;
    disk.serial = ata_text(&identify[20..40]);
    disk.firmware = ata_text(&identify[46..54]);
    let rotation = uint(&identify[434..436]);
    disk.rotation = match rotation {
        1 => Some("SSD".into()),
        0x0401..=0xFFFE => Some(format!("{rotation} RPM")),
        _ => None,
    };
    // Windows' sector size can differ from this one, USB adapters may present 512-byte sectors as 4096.
    let has_long_sectors = uint(&identify[212..214]) & 0xD000 == 0x5000;
    let sector_size = if has_long_sectors { u32_at(&identify, 234) * 2 } else { 512 };

    let data = read(SMART_DATA)?;
    // Both are optional: thresholds are obsolete in newer ATA standards, statistics are missing on older drives.
    let thresholds = read(SMART_THRESHOLDS).unwrap_or_else(|_| vec![0; 512]);
    let statistics = read(DEVICE_STATISTICS).unwrap_or_else(|_| vec![0; 8 * 512]);
    Ok(parse_ata(&data, &thresholds, &statistics, rotation == 1, sector_size))
}

fn ata_read(file: &File, registers: Registers) -> io::Result<Vec<u8>> {
    const HEADER: usize = size_of::<ATA_PASS_THROUGH_EX>();
    let data_len = registers[1] as usize * 512;
    let request = ATA_PASS_THROUGH_EX {
        Length: HEADER as u16,
        AtaFlags: (ATA_FLAGS_DATA_IN | ATA_FLAGS_DRDY_REQUIRED) as u16,
        DataTransferLength: data_len as u32,
        TimeOutValue: 10,
        DataBufferOffset: HEADER,
        CurrentTaskFile: registers,
        ..Default::default()
    };
    let mut buffer = vec![0u8; HEADER + data_len];
    unsafe { buffer.as_mut_ptr().cast::<ATA_PASS_THROUGH_EX>().write_unaligned(request) };

    let mut out = ioctl(file, IOCTL_ATA_PASS_THROUGH, &buffer, buffer.len())?;
    let reply = unsafe { out.as_ptr().cast::<ATA_PASS_THROUGH_EX>().read_unaligned() };
    const ERROR_OR_DEVICE_FAULT: u8 = 0x21;
    if reply.CurrentTaskFile[6] & ERROR_OR_DEVICE_FAULT != 0 {
        return Err(io::Error::other("the drive rejected the S.M.A.R.T. command"));
    }
    Ok(out.split_off(HEADER))
}

/// Sends an ATA command through a USB adapter with SCSI / ATA Translation (SAT).
fn sat_read(file: &File, registers: Registers) -> io::Result<Vec<u8>> {
    let data_len = registers[1] as usize * 512;
    // Most adapters take the 16-byte form, some only the 12-byte one.
    scsi_read(file, &sat_16(registers), data_len)
        .or_else(|_| scsi_read(file, &sat_12(registers), data_len))
}

const PIO_DATA_IN: u8 = 4 << 1;
/// Transfer from the device, length in 512-byte blocks, taken from the sector count register.
const SAT_TRANSFER: u8 = 0x0E;

fn sat_16([feature, sectors, low, mid, high, device, command, _]: Registers) -> [u8; 16] {
    [
        0x85, PIO_DATA_IN, SAT_TRANSFER, 0, feature, 0, sectors, 0, low, 0, mid, 0, high, device,
        command, 0,
    ]
}

fn sat_12([feature, sectors, low, mid, high, device, command, _]: Registers) -> [u8; 12] {
    [0xA1, PIO_DATA_IN, SAT_TRANSFER, feature, sectors, low, mid, high, device, command, 0, 0]
}

fn no_smart() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "This drive has no S.M.A.R.T. data, so its health cannot be checked. \
         That is normal for USB flash drives. For a hard disk or SSD, the USB adapter may be blocking it.",
    )
}

fn scsi_read(file: &File, cdb: &[u8], data_len: usize) -> io::Result<Vec<u8>> {
    const HEADER: usize = size_of::<SCSI_PASS_THROUGH>();
    const SENSE: usize = 32;
    let mut request = SCSI_PASS_THROUGH {
        Length: HEADER as u16,
        CdbLength: cdb.len() as u8,
        SenseInfoLength: SENSE as u8,
        DataIn: SCSI_IOCTL_DATA_IN as u8,
        DataTransferLength: data_len as u32,
        TimeOutValue: 10,
        DataBufferOffset: HEADER + SENSE,
        SenseInfoOffset: HEADER as u32,
        ..Default::default()
    };
    request.Cdb[..cdb.len()].copy_from_slice(cdb);
    let mut buffer = vec![0u8; HEADER + SENSE + data_len];
    unsafe { buffer.as_mut_ptr().cast::<SCSI_PASS_THROUGH>().write_unaligned(request) };

    let mut out = ioctl(file, IOCTL_SCSI_PASS_THROUGH, &buffer, buffer.len())?;
    let reply = unsafe { out.as_ptr().cast::<SCSI_PASS_THROUGH>().read_unaligned() };
    if reply.ScsiStatus != 0 {
        return Err(no_smart());
    }
    Ok(out.split_off(HEADER + SENSE))
}

fn parse_ata(data: &[u8], thresholds: &[u8], statistics: &[u8], ssd: bool, sector_size: u32) -> Smart {
    let entries = |table| <[u8]>::as_chunks::<12>(table).0.iter();
    let mut attributes = Vec::new();
    for entry in entries(&data[2..362]).filter(|entry| entry[0] != 0) {
        let (id, prefailure, current) = (entry[0], entry[1] & 1 != 0, entry[3]);
        let threshold = entries(&thresholds[2..362]).find(|t| t[0] == id).map_or(0, |t| t[1]);
        let raw = uint(&entry[5..11]);
        let temperature = matches!(id, 0xBE | 0xC2);
        let health = if threshold != 0 && current <= threshold && !temperature {
            if prefailure { Health::Bad } else { Health::Caution }
        } else if !ssd && matches!(id, 0x05 | 0xC5 | 0xC6) && raw as u32 != 0 {
            Health::Caution
        } else {
            Health::Good
        };
        attributes.push(Attribute {
            id,
            name: ata_attribute_name(id),
            normalized: Some([current, entry[4], threshold]),
            raw,
            health,
        });
    }

    // Vendors pack extra data in the upper bytes of these raw values.
    let raw = |id| attributes.iter().find(|a| a.id == id).map(|a| a.raw as u32 as u128);
    let life = statistic(statistics, 7, 8).map(|used| 100 - (used as u8).min(100));
    let life_health = if life.is_some_and(|life| life <= 10) { Health::Caution } else { Health::Unknown };
    Smart {
        health: worst(&attributes).max(life_health),
        life_percent: life,
        temperature: raw(0xC2).or(raw(0xBE)).map(|t| t as u8 as i32).filter(|t| *t != 0),
        warning_temperature: if ssd { 60 } else { 50 },
        power_on_hours: raw(0x09),
        power_on_count: raw(0x0C),
        bytes_read: statistic(statistics, 1, 40).map(|sectors| sectors * sector_size as u128),
        bytes_written: statistic(statistics, 1, 24).map(|sectors| sectors * sector_size as u128),
        attributes,
    }
}

/// One value of the ATA Device Statistics log, if the drive supports it and marks it valid.
fn statistic(log: &[u8], page: usize, offset: usize) -> Option<u128> {
    const SUPPORTED_AND_VALID: u8 = 0xC0;
    let page_data = &log[page * 512..][..512];
    let value = &page_data[offset..offset + 8];
    (page_data[2] as usize == page && value[7] & SUPPORTED_AND_VALID == SUPPORTED_AND_VALID)
        .then(|| uint(&value[..6]))
}

fn ata_attribute_name(id: u8) -> &'static str {
    match id {
        0x01 => "Read Error Rate",
        0x02 => "Throughput Performance",
        0x03 => "Spin-Up Time",
        0x04 => "Start/Stop Count",
        0x05 => "Reallocated Sectors Count",
        0x07 => "Seek Error Rate",
        0x08 => "Seek Time Performance",
        0x09 => "Power-On Hours",
        0x0A => "Spin Retry Count",
        0x0B => "Recalibration Retries",
        0x0C => "Power Cycle Count",
        0x0D => "Soft Read Error Rate",
        0x16 => "Current Helium Level",
        0xAA | 0xE8 => "Available Reserved Space",
        0xAB | 0xB5 => "Program Fail Count",
        0xAC | 0xB6 => "Erase Fail Count",
        0xAD | 0xB1 => "Wear Leveling Count",
        0xAE => "Unexpected Power Loss Count",
        0xB3 => "Used Reserved Block Count",
        0xB4 => "Unused Reserved Block Count",
        0xB7 => "Runtime Bad Block",
        0xB8 => "End-to-End Error",
        0xBB => "Reported Uncorrectable Errors",
        0xBC => "Command Timeout",
        0xBD => "High Fly Writes",
        0xBE => "Airflow Temperature",
        0xBF => "G-Sense Error Rate",
        0xC0 => "Power-off Retract Count",
        0xC1 => "Load/Unload Cycle Count",
        0xC2 => "Temperature",
        0xC3 => "Hardware ECC Recovered",
        0xC4 => "Reallocation Event Count",
        0xC5 => "Current Pending Sector Count",
        0xC6 => "Uncorrectable Sector Count",
        0xC7 => "UltraDMA CRC Error Count",
        0xC8 => "Write Error Rate",
        0xE7 => "SSD Life Left",
        0xE9 => "Media Wearout Indicator",
        0xF0 => "Head Flying Hours",
        0xF1 => "Total Host Writes",
        0xF2 => "Total Host Reads",
        0xFE => "Free Fall Protection",
        _ => "Vendor Specific",
    }
}

// ---------------------------------------------------------------- Helpers

fn open(path: &str, access: u32) -> io::Result<File> {
    OpenOptions::new().access_mode(access).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(path)
}

/// The result always has `out_len` bytes, zero-filled past what the driver returned.
fn ioctl(file: &File, code: u32, input: &[u8], out_len: usize) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; out_len];
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input.as_ptr().cast::<c_void>(),
            input.len() as u32,
            out.as_mut_ptr().cast::<c_void>(),
            out_len as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(out) }
}

fn worst(attributes: &[Attribute]) -> Health {
    attributes.iter().map(|a| a.health).max().unwrap_or(Health::Unknown)
}

/// Little-endian unsigned integer of up to 16 bytes.
fn uint(bytes: &[u8]) -> u128 {
    bytes.iter().rev().fold(0, |value, byte| value << 8 | *byte as u128)
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    uint(&bytes[offset..offset + 4]) as u32
}

fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

/// ATA strings store the two characters of each word swapped.
fn ata_text(bytes: &[u8]) -> String {
    text(&bytes.as_chunks().0.iter().flat_map(|&[a, b]| [b, a]).collect::<Vec<_>>())
}

/// Text of a STORAGE_DEVICE_DESCRIPTOR whose offset is stored at `field` (0 means absent).
fn descriptor_text(descriptor: &[u8], field: usize) -> String {
    match u32_at(descriptor, field) as usize {
        0 => String::new(),
        offset => descriptor.get(offset..).map(text).unwrap_or_default(),
    }
}

fn bus_name(bus: STORAGE_BUS_TYPE) -> &'static str {
    match bus {
        BusTypeNvme => "NVM Express",
        BusTypeSata => "Serial ATA",
        BusTypeAta => "Parallel ATA",
        BusTypeUsb => "USB",
        BusTypeRAID => "RAID",
        _ => "Other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvme_log() -> Vec<u8> {
        let mut log = vec![0; 512];
        log[1..3].copy_from_slice(&313u16.to_le_bytes());
        log[3..6].copy_from_slice(&[100, 10, 7]);
        log[48] = 2; // data units written
        log[112..114].copy_from_slice(&500u16.to_le_bytes());
        log[128..130].copy_from_slice(&1234u16.to_le_bytes());
        log
    }

    #[test]
    fn nvme_values_and_health() {
        let smart = parse_nvme(&nvme_log(), 350);
        assert_eq!(smart.health, Health::Good);
        assert_eq!((smart.life_percent, smart.temperature), (Some(93), Some(40)));
        assert_eq!(smart.warning_temperature, 77);
        assert_eq!((smart.power_on_count, smart.power_on_hours), (Some(500), Some(1234)));
        assert_eq!(smart.bytes_written, Some(1_024_000));

        let health_with = |offset: usize, value| {
            let mut log = nvme_log();
            log[offset] = value;
            parse_nvme(&log, 0).health
        };
        assert_eq!(health_with(0, 0b0100), Health::Bad); // reliability degraded
        assert_eq!(health_with(0, 0b0010), Health::Caution); // temperature only
        assert_eq!(health_with(3, 9), Health::Bad); // spare below threshold
        assert_eq!(health_with(5, 90), Health::Caution);
        assert_eq!(health_with(5, 255), Health::Caution); // may exceed 100 %
    }

    fn ata_table(entries: &[[u8; 12]]) -> Vec<u8> {
        let mut table = vec![0; 2];
        table.extend(entries.iter().flatten());
        table.resize(512, 0);
        table
    }

    #[test]
    fn ata_values_and_health() {
        let data = |reallocated_raw, spin_current| {
            ata_table(&[
                [0x05, 0x33, 0, 100, 100, reallocated_raw, 0, 0, 0, 0, 0, 0],
                [0x03, 0x27, 0, spin_current, 90, 0, 0, 0, 0, 0, 0, 0],
                [0x09, 0x32, 0, 99, 99, 0x10, 0x27, 0, 0, 0xAB, 0xCD, 0],
                [0xC2, 0x22, 0, 36, 45, 36, 0, 20, 0, 45, 0, 0],
            ])
        };
        // Thresholds in another order than the values.
        let thresholds = ata_table(&[
            [0x03, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            [0x05, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            [0xC2, 40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ]);
        let no_statistics = vec![0; 8 * 512];
        let parse = |data: Vec<u8>, ssd| parse_ata(&data, &thresholds, &no_statistics, ssd, 512);

        let smart = parse(data(0, 95), false);
        assert_eq!(smart.health, Health::Good);
        assert_eq!((smart.temperature, smart.power_on_hours), (Some(36), Some(10_000)));
        assert_eq!((smart.life_percent, smart.bytes_written), (None, None));
        assert_eq!(smart.attributes[1].normalized, Some([95, 90, 21]));

        assert_eq!(parse(data(8, 95), false).health, Health::Caution); // reallocated sectors
        assert_eq!(parse(data(8, 95), true).health, Health::Good); // normal wear on an SSD
        assert_eq!(parse(data(0, 21), false).health, Health::Bad); // threshold reached
        assert_eq!(parse(vec![0; 512], false).health, Health::Unknown);
    }

    #[test]
    fn ata_device_statistics() {
        let mut log = vec![0; 8 * 512];
        log[512 + 2] = 1;
        log[512 + 24..][..8].copy_from_slice(&[0, 0, 1, 0, 0, 0, 0, 0xC0]);
        log[512 + 40..][..8].copy_from_slice(&[9, 0, 0, 0, 0, 0, 0, 0x80]); // supported, not valid
        log[7 * 512 + 2] = 7;
        log[7 * 512 + 8..][..8].copy_from_slice(&[95, 0, 0, 0, 0, 0, 0, 0xC0]);
        let data = ata_table(&[[0x0C, 0x32, 0, 100, 100, 5, 0, 0, 0, 0, 0, 0]]);
        let smart = parse_ata(&data, &[0; 512], &log, true, 4096);
        assert_eq!((smart.bytes_written, smart.bytes_read), (Some(65_536 * 4096), None));
        assert_eq!((smart.life_percent, smart.health), (Some(5), Health::Caution));
    }

    #[test]
    fn sat_commands() {
        assert_eq!(sat_16(IDENTIFY), *b"\x85\x08\x0e\0\0\0\x01\0\0\0\0\0\0\xa0\xec\0");
        assert_eq!(sat_16(SMART_DATA), *b"\x85\x08\x0e\0\xd0\0\x01\0\0\0\x4f\0\xc2\xa0\xb0\0");
        assert_eq!(sat_12(DEVICE_STATISTICS), *b"\xa1\x08\x0e\xd5\x08\x04\x4f\xc2\xa0\xb0\0\0");
    }

    #[test]
    fn ata_drive_behind_an_adapter() {
        let new_disk = || Disk {
            number: 2,
            model: "USB Adapter".into(),
            serial: String::new(),
            firmware: String::new(),
            interface: "USB",
            rotation: None,
            size: 0,
            letters: String::new(),
            space: None,
            smart: Err(io::ErrorKind::Unsupported.into()),
        };
        let bytes_written = |long_sectors: bool| {
            let mut disk = new_disk();
            let smart = read_ata(&mut disk, |registers| match registers {
                IDENTIFY => {
                    let mut identify = vec![0; 512];
                    identify[54..64].copy_from_slice(b"DW CDW01ZE");
                    identify[434..436].copy_from_slice(&7200u16.to_le_bytes());
                    if long_sectors {
                        identify[212..214].copy_from_slice(&0x5000u16.to_le_bytes());
                        identify[234..238].copy_from_slice(&2048u32.to_le_bytes());
                    }
                    Ok(identify)
                }
                SMART_DATA => Ok(ata_table(&[[0xC5, 0x32, 0, 200, 200, 3, 0, 0, 0, 0, 0, 0]])),
                DEVICE_STATISTICS => {
                    let mut log = vec![0; 8 * 512];
                    log[512 + 2] = 1;
                    log[512 + 24..][..8].copy_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0xC0]);
                    Ok(log)
                }
                _ => Err(io::Error::other("not supported")),
            })
            .unwrap();
            assert_eq!((disk.model.as_str(), disk.rotation.as_deref()), ("WDC WD10EZ", Some("7200 RPM")));
            assert_eq!(smart.health, Health::Caution); // pending sectors
            smart.bytes_written
        };
        assert_eq!(bytes_written(false), Some(5120));
        assert_eq!(bytes_written(true), Some(40960));

        // An adapter that claims success without passing the command on.
        let mut disk = new_disk();
        let result = read_ata(&mut disk, |registers| Ok(vec![0; registers[1] as usize * 512]));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Unsupported);
        assert_eq!(disk.model, "USB Adapter");
    }

    #[test]
    fn ata_strings_are_byte_swapped() {
        assert_eq!(ata_text(b"DW CDW01ZE\0\0"), "WDC WD10EZ");
    }

    /// `cargo test -- --ignored --nocapture` prints what this computer's drives report.
    #[test]
    #[ignore = "reads the real drives"]
    fn real_drives() {
        let disks = scan();
        println!("{disks:#?}");
        // The drive that Windows runs from always has a letter and a readable volume.
        assert!(disks.iter().any(|disk| disk.space.is_some_and(|(free, total)| free <= total)));
    }
}
