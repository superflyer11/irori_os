//! What the printer last said, kept as one picture.
//!
//! Some printers send every value in each report; others send only what changed since the last
//! one, and the whole picture only when asked (`pushall`). So a report is never read on its
//! own: [`Status::merge`] lays it over what is already known, and a value a report leaves out
//! keeps what it had.
//!
//! Everything here came off the network, so everything is bounded: numbers have to be in a
//! plausible range, text is cut to [`MOST_TEXT`] characters, and no more than [`MOST_UNITS`]
//! filament units of [`MOST_SLOTS`] slots each are kept. A value of the wrong type or out of
//! range is passed over, never trusted.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// The most filament units kept: four with four slots and eight with one, as the public client
/// for these printers counts them.
pub const MOST_UNITS: usize = 12;
/// The most slots kept in one unit. Their ids run from 0.
pub const MOST_SLOTS: u8 = 16;
/// The most characters kept of any text.
pub const MOST_TEXT: usize = 64;
/// The most active HMS errors kept from one report.
pub const MOST_HMS: usize = 32;
/// Safe upper bound for the nozzle target temperature (°C).
pub const NOZZLE_TARGET_MAX: f64 = 300.0;
/// Safe upper bound for the bed target temperature (°C).
pub const BED_TARGET_MAX: f64 = 120.0;

/// Bit 23 of `home_flag` is set while the printer's door is open.
const HOME_FLAG_DOOR_OPEN: u64 = 1 << 23;

/// What the printer is doing, from `gcode_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Idle,
    Preparing,
    Printing,
    Paused,
    Finished,
    Failed,
}

impl Stage {
    pub const ALL: [Stage; 6] = [
        Stage::Idle,
        Stage::Preparing,
        Stage::Printing,
        Stage::Paused,
        Stage::Finished,
        Stage::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Idle => "idle",
            Stage::Preparing => "preparing",
            Stage::Printing => "printing",
            Stage::Paused => "paused",
            Stage::Finished => "finished",
            Stage::Failed => "failed",
        }
    }

    /// `None` for a state this doesn't know, which then shows as unknown instead of as the
    /// last state it did know.
    fn read(text: &str) -> Option<Self> {
        Some(match text.to_ascii_lowercase().as_str() {
            "idle" => Stage::Idle,
            "prepare" | "slicing" => Stage::Preparing,
            "running" => Stage::Printing,
            "pause" => Stage::Paused,
            "finish" => Stage::Finished,
            "failed" => Stage::Failed,
            _ => return None,
        })
    }
}

/// What substage the printer is in, from `stg_cur`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintStage {
    Idle,
    Printing,
    AutoBedLeveling,
    HeatbedPreheating,
    SweepingXyMechMode,
    ChangingFilament,
    M400Pause,
    PausedFilamentRunout,
    HeatingHotend,
    CalibratingExtrusion,
    ScanningBedSurface,
    InspectingFirstLayer,
    IdentifyingBuildPlateType,
    CalibratingMicroLidar,
    HomingToolhead,
    CleaningNozzleTip,
    CheckingExtruderTemperature,
    PausedUser,
    PausedFrontCoverFalling,
    CalibratingExtrusionFlow,
    PausedNozzleTemperatureMalfunction,
    PausedHeatBedTemperatureMalfunction,
    FilamentUnloading,
    PausedSkippedStep,
    FilamentLoading,
    CalibratingMotorNoise,
    PausedAmsLost,
    PausedLowFanSpeedHeatBreak,
    PausedChamberTemperatureControlError,
    CoolingChamber,
    PausedUserGcode,
    MotorNoiseShowoff,
    PausedNozzleFilamentCoveredDetected,
    PausedCutterError,
    PausedFirstLayerError,
    PausedNozzleClog,
}

impl PrintStage {
    pub const ALL: [PrintStage; 36] = [
        PrintStage::Idle,
        PrintStage::Printing,
        PrintStage::AutoBedLeveling,
        PrintStage::HeatbedPreheating,
        PrintStage::SweepingXyMechMode,
        PrintStage::ChangingFilament,
        PrintStage::M400Pause,
        PrintStage::PausedFilamentRunout,
        PrintStage::HeatingHotend,
        PrintStage::CalibratingExtrusion,
        PrintStage::ScanningBedSurface,
        PrintStage::InspectingFirstLayer,
        PrintStage::IdentifyingBuildPlateType,
        PrintStage::CalibratingMicroLidar,
        PrintStage::HomingToolhead,
        PrintStage::CleaningNozzleTip,
        PrintStage::CheckingExtruderTemperature,
        PrintStage::PausedUser,
        PrintStage::PausedFrontCoverFalling,
        PrintStage::CalibratingExtrusionFlow,
        PrintStage::PausedNozzleTemperatureMalfunction,
        PrintStage::PausedHeatBedTemperatureMalfunction,
        PrintStage::FilamentUnloading,
        PrintStage::PausedSkippedStep,
        PrintStage::FilamentLoading,
        PrintStage::CalibratingMotorNoise,
        PrintStage::PausedAmsLost,
        PrintStage::PausedLowFanSpeedHeatBreak,
        PrintStage::PausedChamberTemperatureControlError,
        PrintStage::CoolingChamber,
        PrintStage::PausedUserGcode,
        PrintStage::MotorNoiseShowoff,
        PrintStage::PausedNozzleFilamentCoveredDetected,
        PrintStage::PausedCutterError,
        PrintStage::PausedFirstLayerError,
        PrintStage::PausedNozzleClog,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PrintStage::Idle => "idle",
            PrintStage::Printing => "printing",
            PrintStage::AutoBedLeveling => "auto_bed_leveling",
            PrintStage::HeatbedPreheating => "heatbed_preheating",
            PrintStage::SweepingXyMechMode => "sweeping_xy_mech_mode",
            PrintStage::ChangingFilament => "changing_filament",
            PrintStage::M400Pause => "m400_pause",
            PrintStage::PausedFilamentRunout => "paused_filament_runout",
            PrintStage::HeatingHotend => "heating_hotend",
            PrintStage::CalibratingExtrusion => "calibrating_extrusion",
            PrintStage::ScanningBedSurface => "scanning_bed_surface",
            PrintStage::InspectingFirstLayer => "inspecting_first_layer",
            PrintStage::IdentifyingBuildPlateType => "identifying_build_plate_type",
            PrintStage::CalibratingMicroLidar => "calibrating_micro_lidar",
            PrintStage::HomingToolhead => "homing_toolhead",
            PrintStage::CleaningNozzleTip => "cleaning_nozzle_tip",
            PrintStage::CheckingExtruderTemperature => "checking_extruder_temperature",
            PrintStage::PausedUser => "paused_user",
            PrintStage::PausedFrontCoverFalling => "paused_front_cover_falling",
            PrintStage::CalibratingExtrusionFlow => "calibrating_extrusion_flow",
            PrintStage::PausedNozzleTemperatureMalfunction => {
                "paused_nozzle_temperature_malfunction"
            }
            PrintStage::PausedHeatBedTemperatureMalfunction => {
                "paused_heat_bed_temperature_malfunction"
            }
            PrintStage::FilamentUnloading => "filament_unloading",
            PrintStage::PausedSkippedStep => "paused_skipped_step",
            PrintStage::FilamentLoading => "filament_loading",
            PrintStage::CalibratingMotorNoise => "calibrating_motor_noise",
            PrintStage::PausedAmsLost => "paused_ams_lost",
            PrintStage::PausedLowFanSpeedHeatBreak => "paused_low_fan_speed_heat_break",
            PrintStage::PausedChamberTemperatureControlError => {
                "paused_chamber_temperature_control_error"
            }
            PrintStage::CoolingChamber => "cooling_chamber",
            PrintStage::PausedUserGcode => "paused_user_gcode",
            PrintStage::MotorNoiseShowoff => "motor_noise_showoff",
            PrintStage::PausedNozzleFilamentCoveredDetected => {
                "paused_nozzle_filament_covered_detected"
            }
            PrintStage::PausedCutterError => "paused_cutter_error",
            PrintStage::PausedFirstLayerError => "paused_first_layer_error",
            PrintStage::PausedNozzleClog => "paused_nozzle_clog",
        }
    }

    fn read(code: i64) -> Option<Self> {
        Some(match code {
            -1 | 255 => PrintStage::Idle,
            0 => PrintStage::Printing,
            1 => PrintStage::AutoBedLeveling,
            2 => PrintStage::HeatbedPreheating,
            3 => PrintStage::SweepingXyMechMode,
            4 => PrintStage::ChangingFilament,
            5 => PrintStage::M400Pause,
            6 => PrintStage::PausedFilamentRunout,
            7 => PrintStage::HeatingHotend,
            8 => PrintStage::CalibratingExtrusion,
            9 => PrintStage::ScanningBedSurface,
            10 => PrintStage::InspectingFirstLayer,
            11 => PrintStage::IdentifyingBuildPlateType,
            12 | 18 => PrintStage::CalibratingMicroLidar,
            13 => PrintStage::HomingToolhead,
            14 => PrintStage::CleaningNozzleTip,
            15 => PrintStage::CheckingExtruderTemperature,
            16 => PrintStage::PausedUser,
            17 => PrintStage::PausedFrontCoverFalling,
            19 => PrintStage::CalibratingExtrusionFlow,
            20 => PrintStage::PausedNozzleTemperatureMalfunction,
            21 => PrintStage::PausedHeatBedTemperatureMalfunction,
            22 => PrintStage::FilamentUnloading,
            23 => PrintStage::PausedSkippedStep,
            24 => PrintStage::FilamentLoading,
            25 => PrintStage::CalibratingMotorNoise,
            26 => PrintStage::PausedAmsLost,
            27 => PrintStage::PausedLowFanSpeedHeatBreak,
            28 => PrintStage::PausedChamberTemperatureControlError,
            29 => PrintStage::CoolingChamber,
            30 => PrintStage::PausedUserGcode,
            31 => PrintStage::MotorNoiseShowoff,
            32 => PrintStage::PausedNozzleFilamentCoveredDetected,
            33 => PrintStage::PausedCutterError,
            34 => PrintStage::PausedFirstLayerError,
            35 => PrintStage::PausedNozzleClog,
            _ => return None,
        })
    }
}

/// One slot of a filament unit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Slot {
    /// Nothing is in it.
    pub empty: bool,
    /// The filament's type, such as `PLA`, when the printer knows it.
    pub material: Option<String>,
    /// The filament's colour as `#RRGGBB`.
    pub color: Option<String>,
    /// How much is left, 0 to 100, when the printer can tell.
    pub remaining: Option<u8>,
}

/// One filament unit (AMS or AMS HT).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Unit {
    /// Relative humidity in percent, 0 to 100 (`humidity_raw`).
    pub humidity: Option<u8>,
    /// Dryness index, 1 (wettest) to 5 (driest) (`humidity`).
    pub humidity_index: Option<u8>,
    /// Temperature in °C (`temp`).
    pub temperature: Option<f64>,
    /// Remaining drying time in minutes (`dry_time`), 0 when not drying.
    pub dry_time: Option<u32>,
    /// Its slots, by their id.
    pub slots: BTreeMap<u8, Slot>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub stage: Option<Stage>,
    pub print_stage: Option<PrintStage>,
    /// 0 to 100.
    pub progress: Option<u8>,
    pub remaining_minutes: Option<u32>,
    pub layer: Option<u32>,
    pub total_layers: Option<u32>,
    /// °C.
    pub nozzle: Option<f64>,
    /// °C.
    pub nozzle_target: Option<f64>,
    /// °C.
    pub bed: Option<f64>,
    /// °C.
    pub bed_target: Option<f64>,
    /// °C.
    pub chamber: Option<f64>,
    /// Part cooling fan, 0 to 100%.
    pub cooling_fan: Option<u8>,
    /// Auxiliary fan, 0 to 100%.
    pub aux_fan: Option<u8>,
    /// Chamber exhaust fan, 0 to 100%.
    pub chamber_fan: Option<u8>,
    /// True while the door is open (`home_flag` bit 23).
    pub door_open: Option<bool>,
    /// True while the chamber light is on (`lights_report`).
    pub chamber_light: Option<bool>,
    /// Active HMS error codes (`HMS_XXXX-XXXX-XXXX-XXXX`), empty when clear.
    pub hms: Option<Vec<String>>,
    /// Filament units by their id.
    pub units: BTreeMap<u8, Unit>,
}

impl Status {
    /// Lays one message from the printer over what is known. False when it wasn't a status
    /// report (an answer to a command, something unreadable), which changes nothing.
    pub fn merge(&mut self, payload: &[u8]) -> bool {
        let Ok(message) = serde_json::from_slice::<Value>(payload) else {
            return false;
        };
        let Some(print) = message.get("print").and_then(Value::as_object) else {
            return false;
        };
        if print.get("command").and_then(Value::as_str) != Some("push_status") {
            return false;
        }
        if let Some(state) = print.get("gcode_state").and_then(Value::as_str) {
            self.stage = Stage::read(state);
        }
        if let Some(code) = print
            .get("stg_cur")
            .and_then(number)
            .filter(|n| n.fract() == 0.0 && (-1.0..=1000.0).contains(n))
        {
            self.print_stage = PrintStage::read(code as i64);
        }
        let whole = |key: &str, most: f64| {
            number(print.get(key)?)
                .filter(|n| (0.0..=most).contains(n))
                .map(|n| n as u32)
        };
        if let Some(percent) = whole("mc_percent", 100.0) {
            self.progress = Some(percent as u8);
        }
        // Minutes. A print of more than 60 days isn't believed.
        if let Some(minutes) = whole("mc_remaining_time", 86_400.0) {
            self.remaining_minutes = Some(minutes);
        }
        if let Some(layer) = whole("layer_num", 1_000_000.0) {
            self.layer = Some(layer);
        }
        if let Some(layers) = whole("total_layer_num", 1_000_000.0) {
            self.total_layers = Some(layers);
        }
        let degrees = |key: &str| number(print.get(key)?).filter(|n| (-50.0..=500.0).contains(n));
        if let Some(nozzle) = degrees("nozzle_temper") {
            self.nozzle = Some(nozzle);
        }
        if let Some(target) = print
            .get("nozzle_target_temper")
            .and_then(number)
            .filter(|n| (0.0..=NOZZLE_TARGET_MAX).contains(n))
        {
            self.nozzle_target = Some(target);
        }
        if let Some(bed) = degrees("bed_temper") {
            self.bed = Some(bed);
        }
        if let Some(target) = print
            .get("bed_target_temper")
            .and_then(number)
            .filter(|n| (0.0..=BED_TARGET_MAX).contains(n))
        {
            self.bed_target = Some(target);
        }
        if let Some(chamber) = degrees("chamber_temper") {
            self.chamber = Some(chamber);
        }
        if let Some(speed) = print.get("cooling_fan_speed").and_then(fan_percent) {
            self.cooling_fan = Some(speed);
        }
        if let Some(speed) = print.get("big_fan1_speed").and_then(fan_percent) {
            self.aux_fan = Some(speed);
        }
        if let Some(speed) = print.get("big_fan2_speed").and_then(fan_percent) {
            self.chamber_fan = Some(speed);
        }
        if let Some(flags) = print
            .get("home_flag")
            .and_then(number)
            .filter(|n| n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(n))
            .map(|n| n as u64)
        {
            self.door_open = Some(flags & HOME_FLAG_DOOR_OPEN != 0);
        }
        if let Some(lights) = print.get("lights_report").and_then(Value::as_array) {
            for light in lights.iter().take(16) {
                if light.get("node").and_then(Value::as_str) == Some("chamber_light") {
                    match light.get("mode").and_then(Value::as_str) {
                        Some("on" | "flashing") => self.chamber_light = Some(true),
                        Some("off") => self.chamber_light = Some(false),
                        _ => {}
                    }
                }
            }
        }
        if let Some(entries) = print.get("hms").and_then(Value::as_array) {
            let mut codes = Vec::new();
            for entry in entries.iter().take(MOST_HMS) {
                let Some(attr) = entry
                    .get("attr")
                    .and_then(number)
                    .filter(|n| n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(n))
                    .map(|n| n as u32)
                else {
                    continue;
                };
                let Some(code) = entry
                    .get("code")
                    .and_then(number)
                    .filter(|n| n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(n))
                    .map(|n| n as u32)
                else {
                    continue;
                };
                codes.push(format!(
                    "HMS_{:04X}-{:04X}-{:04X}-{:04X}",
                    attr >> 16,
                    attr & 0xffff,
                    code >> 16,
                    code & 0xffff,
                ));
            }
            self.hms = Some(codes);
        }
        let ams = print.get("ams");
        let units = ams.and_then(|ams| ams.get("ams")).and_then(Value::as_array);
        let ams_exist_bits = ams
            .and_then(|ams| ams.get("ams_exist_bits"))
            .and_then(Value::as_str)
            .filter(|bits| !bits.is_empty() && bits.len() <= 16)
            .and_then(|bits| u64::from_str_radix(bits, 16).ok());
        // Which slots hold a spool, when the printer says: hex, one bit per slot of a four-slot
        // unit, bit `unit * 4 + slot`.
        let holding = ams
            .and_then(|ams| ams.get("tray_exist_bits"))
            .and_then(Value::as_str)
            .filter(|bits| bits.len() <= 16)
            .and_then(|bits| u64::from_str_radix(bits, 16).ok());
        match units {
            Some(list) if list.is_empty() => {
                // An explicit empty list means no AMS units are attached.
                self.units.clear();
            }
            Some(list) => {
                // When `ams_exist_bits` is present, this is a full AMS inventory rather than a
                // partial single-unit delta, so previously seen units absent here were detached.
                if ams_exist_bits.is_some() {
                    let present: BTreeSet<u8> = list
                        .iter()
                        .take(MOST_UNITS)
                        .filter_map(|unit| unit.get("id").and_then(small))
                        .collect();
                    self.units.retain(|id, _| present.contains(id));
                }
                for unit in list.iter().take(MOST_UNITS) {
                    self.merge_unit(unit, holding);
                }
            }
            None => {
                if let Some(bits) = ams_exist_bits {
                    self.units
                        .retain(|id, _| *id >= 64 || (bits >> u32::from(*id)) & 1 == 1);
                }
            }
        }
        true
    }

    fn merge_unit(&mut self, unit: &Value, holding: Option<u64>) {
        let Some(id) = unit.get("id").and_then(small) else {
            return;
        };
        let unit_id = id;
        if !self.units.contains_key(&id) && self.units.len() >= MOST_UNITS {
            return;
        }
        let entry = self.units.entry(id).or_default();
        if let Some(humidity) = unit
            .get("humidity_raw")
            .and_then(number)
            .filter(|n| (0.0..=100.0).contains(n))
        {
            entry.humidity = Some(humidity.round() as u8);
        }
        if let Some(index) = unit
            .get("humidity")
            .and_then(number)
            .filter(|n| n.fract() == 0.0 && (1.0..=5.0).contains(n))
        {
            entry.humidity_index = Some(index as u8);
        }
        if let Some(temp) = unit
            .get("temp")
            .and_then(number)
            .filter(|n| (-50.0..=150.0).contains(n))
        {
            entry.temperature = Some(temp);
        }
        if let Some(dry_time) = unit
            .get("dry_time")
            .and_then(number)
            .filter(|n| n.fract() == 0.0 && (0.0..=10_080.0).contains(n))
        {
            entry.dry_time = Some(dry_time as u32);
        }
        let slots = &mut entry.slots;
        let reported = unit.get("tray").and_then(Value::as_array);
        for tray in reported.into_iter().flatten().take(usize::from(MOST_SLOTS)) {
            let Some(tray) = tray.as_object() else {
                continue;
            };
            let Some(id) = tray.get("id").and_then(small).filter(|id| *id < MOST_SLOTS) else {
                continue;
            };
            let slot = slots.entry(id).or_default();
            // A slot with nothing in it is reported as its id alone, as the public client for
            // these printers reads it too. But when the same report says the slot holds a
            // spool, the id alone is no news, and what was known stays.
            if tray.len() == 1 {
                if holds(holding, unit_id, id) == Some(true) {
                    continue;
                }
                *slot = Slot {
                    empty: true,
                    ..Slot::default()
                };
                continue;
            }
            slot.empty = false;
            if let Some(material) = tray.get("tray_type").and_then(Value::as_str) {
                slot.material = Some(cut(material)).filter(|material| !material.is_empty());
            }
            if let Some(color) = tray.get("tray_color").and_then(Value::as_str) {
                slot.color = rgb(color);
            }
            // Below 0 is how the printer says it can't tell.
            if let Some(left) = tray.get("remain").and_then(number) {
                slot.remaining = Some(left)
                    .filter(|n| (0.0..=100.0).contains(n))
                    .map(|n| n as u8);
            }
        }
    }
}

/// Whether `tray_exist_bits` says this slot holds a spool. Only four-slot units below the
/// single-slot ids (128 on) are in it, and only as far as 64 bits reach.
fn holds(holding: Option<u64>, unit: u8, slot: u8) -> Option<bool> {
    let bit = u32::from(unit) * 4 + u32::from(slot);
    (unit < 128 && slot < 4 && bit < 64).then(|| holding.map(|bits| bits >> bit & 1 == 1))?
}

/// A number, however the printer wrote it: `4`, `22.7`, `"4"`, `"22.7"`.
fn number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) if text.len() <= 16 => text.trim().parse().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

/// A Bambu fan speed step (0 to 15), as a percentage (0 to 100).
fn fan_percent(value: &Value) -> Option<u8> {
    let raw = number(value).filter(|n| n.fract() == 0.0 && (0.0..=15.0).contains(n))?;
    Some((raw * 100.0 / 15.0).round() as u8)
}

/// An id: a whole number from 0 to 255.
fn small(value: &Value) -> Option<u8> {
    number(value)
        .filter(|n| n.fract() == 0.0 && (0.0..=255.0).contains(n))
        .map(|n| n as u8)
}

/// Text off the network: no control characters, and no longer than [`MOST_TEXT`].
fn cut(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MOST_TEXT)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// `RRGGBBAA` as the printer sends it, to `#RRGGBB`.
fn rgb(color: &str) -> Option<String> {
    (color.len() == 8 && color.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("#{}", color[..6].to_ascii_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report(print: Value) -> Vec<u8> {
        let mut print = print;
        print["command"] = json!("push_status");
        json!({ "print": print }).to_string().into_bytes()
    }

    /// A whole picture: a print under way, and one unit with two filaments and an empty slot.
    fn full() -> Status {
        let mut status = Status::default();
        assert!(status.merge(&report(json!({
            "gcode_state": "RUNNING", "mc_percent": 40, "mc_remaining_time": 75,
            "layer_num": 12, "total_layer_num": 120,
            "nozzle_temper": 219.5, "bed_temper": 60.0,
            "ams": { "ams": [{ "id": "0", "tray": [
                { "id": "0", "tray_type": "PLA", "tray_color": "00ae42ff", "remain": 80 },
                { "id": "1", "tray_type": "PETG", "tray_color": "FFFFFFFF", "remain": -1 },
                { "id": "2" },
            ]}]},
        }))));
        status
    }

    #[test]
    fn a_full_report_is_read() {
        let status = full();
        assert_eq!(status.stage, Some(Stage::Printing));
        assert_eq!(status.progress, Some(40));
        assert_eq!(status.remaining_minutes, Some(75));
        assert_eq!((status.layer, status.total_layers), (Some(12), Some(120)));
        assert_eq!((status.nozzle, status.bed), (Some(219.5), Some(60.0)));
        let slots = &status.units[&0].slots;
        assert_eq!(slots[&0].material.as_deref(), Some("PLA"));
        assert_eq!(slots[&0].color.as_deref(), Some("#00AE42"));
        assert_eq!(slots[&0].remaining, Some(80));
        assert_eq!(slots[&1].remaining, None);
        assert!(slots[&2].empty && !slots[&0].empty);
    }

    #[test]
    fn a_partial_report_changes_only_what_it_names() {
        let mut status = full();
        let before = status.clone();
        assert!(status.merge(&report(json!({ "mc_percent": 41, "nozzle_temper": 220.0 }))));
        assert_eq!(status.progress, Some(41));
        assert_eq!(status.nozzle, Some(220.0));
        let untouched = Status {
            progress: before.progress,
            nozzle: before.nozzle,
            ..status.clone()
        };
        assert_eq!(untouched, before);
    }

    #[test]
    fn a_report_of_one_slot_keeps_the_others() {
        let mut status = full();
        let before = status.clone();
        assert!(status.merge(&report(json!({
            "ams": { "ams": [{ "id": "0", "tray": [{ "id": "0", "remain": 79 }] }] }
        }))));
        let slots = &status.units[&0].slots;
        assert_eq!(slots[&0].remaining, Some(79));
        assert_eq!(slots[&0].material.as_deref(), Some("PLA"));
        assert_eq!(slots[&1], before.units[&0].slots[&1]);
        assert_eq!(slots[&2], before.units[&0].slots[&2]);
        // And a slot that is emptied loses what it held.
        assert!(status.merge(&report(json!({
            "ams": { "ams": [{ "id": "0", "tray": [{ "id": "1" }] }] }
        }))));
        let emptied = Slot {
            empty: true,
            ..Slot::default()
        };
        assert_eq!(status.units[&0].slots[&1], emptied);
    }

    #[test]
    fn a_slot_said_to_hold_a_spool_is_not_emptied_by_its_id_alone() {
        let mut status = full();
        let before = status.clone();
        // Slots 0 and 1 hold a spool (bits 0 and 1); slot 2 doesn't.
        assert!(status.merge(&report(json!({
            "ams": { "tray_exist_bits": "3", "ams": [{ "id": "0", "tray": [
                { "id": "0" }, { "id": "1" }, { "id": "2" },
            ]}]}
        }))));
        assert_eq!(status, before);
        // Without the bit, the id alone still empties the slot.
        assert!(status.merge(&report(json!({
            "ams": { "tray_exist_bits": "1", "ams": [{ "id": "0", "tray": [{ "id": "1" }] }] }
        }))));
        assert!(status.units[&0].slots[&1].empty);
        assert_eq!(status.units[&0].slots[&0], before.units[&0].slots[&0]);
    }

    #[test]
    fn numbers_written_as_text_are_read_and_nonsense_is_passed_over() {
        let mut status = full();
        let before = status.clone();
        assert!(status.merge(&report(json!({
            "mc_percent": "55", "layer_num": "13", "bed_temper": "61.5"
        }))));
        assert_eq!(status.progress, Some(55));
        assert_eq!(status.layer, Some(13));
        assert_eq!(status.bed, Some(61.5));
        let mut status = before.clone();
        assert!(status.merge(&report(json!({
            "mc_percent": 250, "mc_remaining_time": -1, "layer_num": null,
            "total_layer_num": [1], "nozzle_temper": 9000, "bed_temper": "NaN",
            "ams": { "ams": [{ "id": "0", "tray": [{ "id": 99, "tray_type": "PLA" }] }] },
        }))));
        assert_eq!(status, before);
    }

    #[test]
    fn a_state_it_does_not_know_shows_as_unknown() {
        let mut status = full();
        assert!(status.merge(&report(json!({ "gcode_state": "SOMETHING_NEW" }))));
        assert_eq!(status.stage, None);
        for (said, stage) in [
            ("IDLE", Stage::Idle),
            ("PREPARE", Stage::Preparing),
            ("PAUSE", Stage::Paused),
            ("FINISH", Stage::Finished),
            ("FAILED", Stage::Failed),
        ] {
            assert!(status.merge(&report(json!({ "gcode_state": said }))));
            assert_eq!(status.stage, Some(stage));
        }
    }

    #[test]
    fn what_is_not_a_status_report_changes_nothing() {
        let mut status = full();
        let before = status.clone();
        assert!(!status.merge(b"not json"));
        assert!(!status.merge(br#"{"print":{"command":"pause","mc_percent":1}}"#));
        assert!(!status.merge(br#"{"info":{"command":"get_version"}}"#));
        assert_eq!(status, before);
    }

    #[test]
    fn units_slots_and_text_are_bounded() {
        let mut status = Status::default();
        let units: Vec<Value> = (0..40)
            .map(|unit| {
                let trays: Vec<Value> = (0..40)
                    .map(|tray| json!({ "id": tray, "tray_type": "X".repeat(5000) }))
                    .collect();
                json!({ "id": unit, "tray": trays })
            })
            .collect();
        assert!(status.merge(&report(json!({ "ams": { "ams": units } }))));
        assert_eq!(status.units.len(), MOST_UNITS);
        // A second report can't add the units the first one was refused.
        assert!(status.merge(&report(
            json!({ "ams": { "ams": [{ "id": 200, "tray": [] }] } })
        )));
        assert_eq!(status.units.len(), MOST_UNITS);
        for unit in status.units.values() {
            assert_eq!(unit.slots.len(), usize::from(MOST_SLOTS));
            for slot in unit.slots.values() {
                assert_eq!(slot.material.as_ref().map(String::len), Some(MOST_TEXT));
            }
        }
    }

    #[test]
    fn fans_door_chamber_light_stage_targets_and_hms_are_read() {
        let mut status = Status::default();
        assert!(status.merge(&report(json!({
            "chamber_temper": 38.5,
            "nozzle_target_temper": 220,
            "bed_target_temper": 60,
            "cooling_fan_speed": "15",
            "big_fan1_speed": "9",
            "big_fan2_speed": "0",
            "home_flag": 0x0080_0007u32,
            "lights_report": [
                { "node": "work_light", "mode": "off" },
                { "node": "chamber_light", "mode": "on" },
            ],
            "stg_cur": 1,
            "hms": [
                { "attr": 0x0300_0100u32, "code": 0x0001_0007u32 },
            ],
        }))));
        assert_eq!(status.chamber, Some(38.5));
        assert_eq!(status.nozzle_target, Some(220.0));
        assert_eq!(status.bed_target, Some(60.0));
        assert_eq!(status.cooling_fan, Some(100));
        assert_eq!(status.aux_fan, Some(60));
        assert_eq!(status.chamber_fan, Some(0));
        assert_eq!(status.door_open, Some(true));
        assert_eq!(status.chamber_light, Some(true));
        assert_eq!(status.print_stage, Some(PrintStage::AutoBedLeveling));
        assert_eq!(
            status.hms.as_deref(),
            Some(&["HMS_0300-0100-0001-0007".to_owned()][..])
        );

        // Door closed, light off, HMS cleared, idle stage, out-of-bounds values ignored.
        assert!(status.merge(&report(json!({
            "home_flag": 0x0000_0007u32,
            "lights_report": [{ "node": "chamber_light", "mode": "off" }],
            "stg_cur": 255,
            "hms": [],
            "cooling_fan_speed": "16",
            "nozzle_target_temper": 450,
            "bed_target_temper": 200,
        }))));
        assert_eq!(status.door_open, Some(false));
        assert_eq!(status.chamber_light, Some(false));
        assert_eq!(status.print_stage, Some(PrintStage::Idle));
        assert_eq!(status.hms.as_deref(), Some(&[][..]));
        // Out-of-bounds values were passed over.
        assert_eq!(status.cooling_fan, Some(100));
        assert_eq!(status.nozzle_target, Some(220.0));
        assert_eq!(status.bed_target, Some(60.0));

        // Unknown print stage shows as unknown rather than keeping the old one.
        assert!(status.merge(&report(json!({ "stg_cur": 99 }))));
        assert_eq!(status.print_stage, None);
    }

    #[test]
    fn hms_entries_are_bounded() {
        let mut status = Status::default();
        let entries: Vec<Value> = (0..100).map(|i| json!({ "attr": i, "code": i })).collect();
        assert!(status.merge(&report(json!({ "hms": entries }))));
        assert_eq!(status.hms.as_ref().map(Vec::len), Some(MOST_HMS));
    }

    #[test]
    fn ams_unit_environment_and_drying_are_read() {
        let mut status = Status::default();
        assert!(status.merge(&report(json!({
            "ams": {
                "ams_exist_bits": "1",
                "ams": [{
                    "id": "0",
                    "humidity": "4",
                    "humidity_raw": "28",
                    "temp": "31.5",
                    "dry_time": 180,
                    "tray": [{ "id": "0", "tray_type": "PETG" }],
                }]
            }
        }))));
        let unit = &status.units[&0];
        assert_eq!(unit.humidity, Some(28));
        assert_eq!(unit.humidity_index, Some(4));
        assert_eq!(unit.temperature, Some(31.5));
        assert_eq!(unit.dry_time, Some(180));

        // Out-of-range environment values are passed over.
        assert!(status.merge(&report(json!({
            "ams": { "ams": [{ "id": "0", "humidity": "9", "humidity_raw": "150", "temp": "999", "dry_time": -5 }] }
        }))));
        let unit = &status.units[&0];
        assert_eq!(unit.humidity, Some(28));
        assert_eq!(unit.humidity_index, Some(4));
        assert_eq!(unit.temperature, Some(31.5));
        assert_eq!(unit.dry_time, Some(180));
    }

    #[test]
    fn detached_ams_units_are_removed_on_full_inventory_or_empty_list() {
        let mut status = Status::default();
        assert!(status.merge(&report(json!({
            "ams": {
                "ams_exist_bits": "3",
                "ams": [
                    { "id": "0", "tray": [{ "id": "0", "tray_type": "PLA" }] },
                    { "id": "1", "tray": [{ "id": "0", "tray_type": "ABS" }] },
                ]
            }
        }))));
        assert_eq!(status.units.keys().copied().collect::<Vec<_>>(), [0, 1]);

        // Unit 1 detached in a full inventory report (`ams_exist_bits` present).
        assert!(status.merge(&report(json!({
            "ams": {
                "ams_exist_bits": "1",
                "ams": [{ "id": "0", "tray": [{ "id": "0", "tray_type": "PLA" }] }]
            }
        }))));
        assert_eq!(status.units.keys().copied().collect::<Vec<_>>(), [0]);

        // Empty `ams` list removes the remaining unit.
        assert!(status.merge(&report(json!({ "ams": { "ams": [] } }))));
        assert!(status.units.is_empty());

        // `ams_exist_bits` alone without `ams` array also removes missing standard units.
        assert!(status.merge(&report(json!({
            "ams": { "ams": [{ "id": "0", "tray": [{ "id": "0", "tray_type": "PLA" }] }] }
        }))));
        assert_eq!(status.units.len(), 1);
        assert!(status.merge(&report(json!({ "ams": { "ams_exist_bits": "0" } }))));
        assert!(status.units.is_empty());
    }
}
