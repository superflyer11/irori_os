//! The printer's status, as an Irori device, its entities and their states, plus commands.
//!
//! One device per printer, named after its serial number's last characters. Its main entity is
//! what it is doing. Each filament unit reports its temperature, humidity, drying state, and each
//! slot's material, colour and remaining percentage. Controls cover pause, resume, stop, the
//! chamber light, and nozzle and bed target temperatures.
//!
//! Ids are built from the serial number, so they survive a new address.

use std::collections::BTreeMap;

use irori_protocol::ServiceError;
use irori_types::{
    AttributeKey, Attributes, BinarySensorCapabilities, BinarySensorClass, BinarySensorState,
    ButtonCapabilities, Capabilities, DeviceDescription, EntityCategory, EntityDescription,
    LightCapabilities, LightState, Name, NumberCapabilities, NumberMode, NumberState,
    SensorCapabilities, SensorClass, SensorState, SensorValue, SensorValueType, Service,
    ServiceCall, State, StateClass, UniqueId,
};
use serde_json::json;

use crate::status::{BED_TARGET_MAX, NOZZLE_TARGET_MAX, PrintStage, Slot, Stage, Status, Unit};

/// What a slot with nothing in it reports.
pub const EMPTY: &str = "empty";

#[derive(Debug, Clone, PartialEq)]
pub struct Described {
    pub device: DeviceDescription,
    pub entities: Vec<EntityDescription>,
}

/// One entity's state, with what goes beside it.
pub type Reading = (UniqueId, Option<State>, Attributes);

fn id(text: String) -> Result<UniqueId, String> {
    UniqueId::try_from(text).map_err(|error| error.to_string())
}

fn name(text: &str) -> Result<Name, String> {
    Name::try_from(text).map_err(|error| error.to_string())
}

struct Kind {
    suffix: &'static str,
    name: &'static str,
    class: Option<SensorClass>,
    unit: Option<&'static str>,
    read: fn(&Status) -> Option<f64>,
}

const NUMBERS: [Kind; 10] = [
    Kind {
        suffix: "progress",
        name: "Progress",
        class: None,
        unit: Some("%"),
        read: |status| status.progress.map(f64::from),
    },
    Kind {
        suffix: "remaining",
        name: "Remaining time",
        class: Some(SensorClass::Duration),
        unit: Some("min"),
        read: |status| status.remaining_minutes.map(f64::from),
    },
    Kind {
        suffix: "layer",
        name: "Layer",
        class: None,
        unit: None,
        read: |status| status.layer.map(f64::from),
    },
    Kind {
        suffix: "layers",
        name: "Total layers",
        class: None,
        unit: None,
        read: |status| status.total_layers.map(f64::from),
    },
    Kind {
        suffix: "nozzle",
        name: "Nozzle temperature",
        class: Some(SensorClass::Temperature),
        unit: Some("°C"),
        read: |status| status.nozzle,
    },
    Kind {
        suffix: "bed",
        name: "Bed temperature",
        class: Some(SensorClass::Temperature),
        unit: Some("°C"),
        read: |status| status.bed,
    },
    Kind {
        suffix: "chamber",
        name: "Chamber temperature",
        class: Some(SensorClass::Temperature),
        unit: Some("°C"),
        read: |status| status.chamber,
    },
    Kind {
        suffix: "cooling_fan",
        name: "Part cooling fan",
        class: None,
        unit: Some("%"),
        read: |status| status.cooling_fan.map(f64::from),
    },
    Kind {
        suffix: "aux_fan",
        name: "Aux fan",
        class: None,
        unit: Some("%"),
        read: |status| status.aux_fan.map(f64::from),
    },
    Kind {
        suffix: "chamber_fan",
        name: "Chamber fan",
        class: None,
        unit: Some("%"),
        read: |status| status.chamber_fan.map(f64::from),
    },
];

fn entity(
    device: &UniqueId,
    unique_id: String,
    label: Option<&str>,
    capabilities: Capabilities,
    entity_category: Option<EntityCategory>,
) -> Result<EntityDescription, String> {
    Ok(EntityDescription {
        table: None,
        description: None,
        unique_id: id(unique_id)?,
        name: label.map(name).transpose()?,
        device_unique_id: Some(device.clone()),
        suggested_object_id: None,
        capabilities,
        entity_category,
    })
}

fn sensor(
    device: &UniqueId,
    unique_id: String,
    label: Option<&str>,
    capabilities: SensorCapabilities,
) -> Result<EntityDescription, String> {
    entity(
        device,
        unique_id,
        label,
        Capabilities::Sensor(capabilities),
        None,
    )
}

fn binary_sensor(
    device: &UniqueId,
    unique_id: String,
    label: &str,
    class: BinarySensorClass,
    category: Option<EntityCategory>,
) -> Result<EntityDescription, String> {
    entity(
        device,
        unique_id,
        Some(label),
        Capabilities::BinarySensor(BinarySensorCapabilities {
            device_class: Some(class),
        }),
        category,
    )
}

fn button(device: &UniqueId, unique_id: String, label: &str) -> Result<EntityDescription, String> {
    entity(
        device,
        unique_id,
        Some(label),
        Capabilities::Button(ButtonCapabilities::default()),
        None,
    )
}

fn temperature_target(
    device: &UniqueId,
    unique_id: String,
    label: &str,
    max: f64,
) -> Result<EntityDescription, String> {
    entity(
        device,
        unique_id,
        Some(label),
        Capabilities::Number(NumberCapabilities {
            min: 0.0,
            max,
            step: 1.0,
            unit: Some("°C".to_owned()),
            device_class: Some(SensorClass::Temperature),
            mode: NumberMode::Box,
        }),
        None,
    )
}

fn measured(class: Option<SensorClass>, unit: Option<&str>) -> SensorCapabilities {
    SensorCapabilities {
        value_type: SensorValueType::Number,
        device_class: class,
        unit: unit.map(str::to_owned),
        state_class: Some(StateClass::Measurement),
        options: Vec::new(),
    }
}

fn text(options: Vec<String>) -> SensorCapabilities {
    SensorCapabilities {
        value_type: SensorValueType::Text,
        device_class: None,
        unit: None,
        state_class: None,
        options,
    }
}

fn unit_name(unit: u8) -> String {
    if unit >= 128 {
        format!("Filament unit HT {}", unit - 127)
    } else {
        format!("Filament unit {}", unit + 1)
    }
}

/// Units and slots count from 1 for people. The single-slot units' ids start at 128: their one
/// slot needs no number, but any other slot one of them reports gets one, so no two names match.
fn slot_name(unit: u8, slot: u8) -> String {
    let slot_number = u16::from(slot) + 1;
    match (unit, slot) {
        (128.., 0) => format!("Filament unit HT {}", unit - 127),
        (128.., _) => format!("Filament unit HT {} slot {slot_number}", unit - 127),
        _ => format!("Filament unit {} slot {slot_number}", unit + 1),
    }
}

fn unit_id(serial: &str, unit: u8, suffix: &str) -> String {
    format!("{serial}-unit{unit}-{suffix}")
}

fn slot_id(serial: &str, unit: u8, slot: u8) -> String {
    format!("{serial}-unit{unit}-slot{slot}")
}

pub fn describe(serial: &str, status: &Status) -> Result<Described, String> {
    let device = id(serial.to_owned())?;
    let tail = &serial[serial.len().saturating_sub(4)..];
    let mut entities = vec![
        sensor(
            &device,
            format!("{serial}-state"),
            // The device's main feature: it takes the device's name.
            None,
            text(
                Stage::ALL
                    .iter()
                    .map(|stage| stage.as_str().to_owned())
                    .collect(),
            ),
        )?,
        sensor(
            &device,
            format!("{serial}-stage"),
            Some("Print stage"),
            text(
                PrintStage::ALL
                    .iter()
                    .map(|stage| stage.as_str().to_owned())
                    .collect(),
            ),
        )?,
    ];
    for kind in &NUMBERS {
        let unique_id = format!("{serial}-{}", kind.suffix);
        entities.push(sensor(
            &device,
            unique_id,
            Some(kind.name),
            measured(kind.class, kind.unit),
        )?);
    }
    entities.push(binary_sensor(
        &device,
        format!("{serial}-door"),
        "Door",
        BinarySensorClass::Door,
        None,
    )?);
    entities.push(binary_sensor(
        &device,
        format!("{serial}-hms"),
        "HMS errors",
        BinarySensorClass::Problem,
        Some(EntityCategory::Diagnostic),
    )?);
    entities.push(entity(
        &device,
        format!("{serial}-chamber_light"),
        Some("Chamber light"),
        Capabilities::Light(LightCapabilities::default()),
        None,
    )?);
    entities.push(temperature_target(
        &device,
        format!("{serial}-nozzle_target"),
        "Nozzle target temperature",
        NOZZLE_TARGET_MAX,
    )?);
    entities.push(temperature_target(
        &device,
        format!("{serial}-bed_target"),
        "Bed target temperature",
        BED_TARGET_MAX,
    )?);
    entities.push(button(&device, format!("{serial}-pause"), "Pause")?);
    entities.push(button(&device, format!("{serial}-resume"), "Resume")?);
    entities.push(button(&device, format!("{serial}-stop"), "Stop")?);

    for (unit_number, unit) in &status.units {
        let base = unit_name(*unit_number);
        entities.push(sensor(
            &device,
            unit_id(serial, *unit_number, "temp"),
            Some(&format!("{base} temperature")),
            measured(Some(SensorClass::Temperature), Some("°C")),
        )?);
        entities.push(sensor(
            &device,
            unit_id(serial, *unit_number, "humidity"),
            Some(&format!("{base} humidity")),
            measured(Some(SensorClass::Humidity), Some("%")),
        )?);
        entities.push(binary_sensor(
            &device,
            unit_id(serial, *unit_number, "drying"),
            &format!("{base} drying"),
            BinarySensorClass::Running,
            None,
        )?);
        entities.push(sensor(
            &device,
            unit_id(serial, *unit_number, "dry_time"),
            Some(&format!("{base} drying time")),
            measured(Some(SensorClass::Duration), Some("min")),
        )?);
        for slot in unit.slots.keys() {
            let label = slot_name(*unit_number, *slot);
            let unique_id = slot_id(serial, *unit_number, *slot);
            entities.push(sensor(&device, unique_id, Some(&label), text(Vec::new()))?);
        }
    }
    Ok(Described {
        device: DeviceDescription {
            unique_id: device,
            name: name(&format!("Bambu Lab printer {tail}"))?,
            manufacturer: Some("Bambu Lab".to_owned()),
            model: None,
            sw_version: None,
            hw_version: None,
            serial_number: Some(serial.to_owned()),
            suggested_area: None,
            via_device_unique_id: None,
            connections: Vec::new(),
        },
        entities,
    })
}

fn said(value: SensorValue) -> Option<State> {
    Some(State::Sensor(SensorState { value }))
}

fn attr_key(key: &str) -> Result<AttributeKey, String> {
    AttributeKey::try_from(key).map_err(|error| error.to_string())
}

fn hms_reading(hms: Option<&Vec<String>>) -> Result<(Option<State>, Attributes), String> {
    let Some(codes) = hms else {
        return Ok((None, BTreeMap::new()));
    };
    let state = Some(State::BinarySensor(BinarySensorState {
        on: !codes.is_empty(),
    }));
    let mut attributes = BTreeMap::new();
    if !codes.is_empty() {
        attributes.insert(attr_key("count")?, codes.len().into());
        attributes.insert(attr_key("codes")?, json!(codes));
    }
    Ok((state, attributes))
}

fn humidity_reading(unit: &Unit) -> Result<(Option<State>, Attributes), String> {
    let state = unit
        .humidity
        .and_then(|percent| said(SensorValue::Number(f64::from(percent))));
    let mut attributes = BTreeMap::new();
    if let Some(index) = unit.humidity_index {
        attributes.insert(attr_key("index")?, index.into());
    }
    Ok((state, attributes))
}

fn slot_reading(slot: &Slot) -> Result<(Option<State>, Attributes), String> {
    let state = match (&slot.material, slot.empty) {
        (_, true) => said(SensorValue::Text(EMPTY.to_owned())),
        (Some(material), false) => said(SensorValue::Text(material.clone())),
        (None, false) => None,
    };
    let mut attributes = BTreeMap::new();
    if let Some(color) = &slot.color {
        attributes.insert(attr_key("color")?, color.clone().into());
    }
    if let Some(remaining) = slot.remaining {
        attributes.insert(attr_key("remaining_percent")?, remaining.into());
    }
    Ok((state, attributes))
}

/// Every entity [`describe`] names, with its state now: unknown for what the printer hasn't
/// said.
pub fn readings(serial: &str, status: &Status) -> Result<Vec<Reading>, String> {
    let stage = status
        .stage
        .and_then(|stage| said(SensorValue::Text(stage.as_str().to_owned())));
    let print_stage = status
        .print_stage
        .and_then(|stage| said(SensorValue::Text(stage.as_str().to_owned())));
    let mut readings = vec![
        (id(format!("{serial}-state"))?, stage, BTreeMap::new()),
        (id(format!("{serial}-stage"))?, print_stage, BTreeMap::new()),
    ];
    for kind in &NUMBERS {
        let state = (kind.read)(status).and_then(|number| said(SensorValue::Number(number)));
        readings.push((
            id(format!("{serial}-{}", kind.suffix))?,
            state,
            BTreeMap::new(),
        ));
    }
    let door = status
        .door_open
        .map(|on| State::BinarySensor(BinarySensorState { on }));
    readings.push((id(format!("{serial}-door"))?, door, BTreeMap::new()));
    let (hms_state, hms_attrs) = hms_reading(status.hms.as_ref())?;
    readings.push((id(format!("{serial}-hms"))?, hms_state, hms_attrs));
    let light = status.chamber_light.map(|on| {
        State::Light(LightState {
            on,
            brightness: None,
            color_mode: None,
            color_temp_kelvin: None,
            rgb: None,
        })
    });
    readings.push((
        id(format!("{serial}-chamber_light"))?,
        light,
        BTreeMap::new(),
    ));
    let nozzle_target = status
        .nozzle_target
        .map(|value| State::Number(NumberState { value }));
    readings.push((
        id(format!("{serial}-nozzle_target"))?,
        nozzle_target,
        BTreeMap::new(),
    ));
    let bed_target = status
        .bed_target
        .map(|value| State::Number(NumberState { value }));
    readings.push((
        id(format!("{serial}-bed_target"))?,
        bed_target,
        BTreeMap::new(),
    ));
    for suffix in ["pause", "resume", "stop"] {
        readings.push((id(format!("{serial}-{suffix}"))?, None, BTreeMap::new()));
    }
    for (unit_number, unit) in &status.units {
        let temp = unit
            .temperature
            .and_then(|value| said(SensorValue::Number(value)));
        readings.push((
            id(unit_id(serial, *unit_number, "temp"))?,
            temp,
            BTreeMap::new(),
        ));
        let (humidity_state, humidity_attrs) = humidity_reading(unit)?;
        readings.push((
            id(unit_id(serial, *unit_number, "humidity"))?,
            humidity_state,
            humidity_attrs,
        ));
        let drying = unit
            .dry_time
            .map(|mins| State::BinarySensor(BinarySensorState { on: mins > 0 }));
        readings.push((
            id(unit_id(serial, *unit_number, "drying"))?,
            drying,
            BTreeMap::new(),
        ));
        let dry_time = unit
            .dry_time
            .and_then(|mins| said(SensorValue::Number(f64::from(mins))));
        readings.push((
            id(unit_id(serial, *unit_number, "dry_time"))?,
            dry_time,
            BTreeMap::new(),
        ));
        for (number, slot) in &unit.slots {
            let (state, attributes) = slot_reading(slot)?;
            readings.push((
                id(slot_id(serial, *unit_number, *number))?,
                state,
                attributes,
            ));
        }
    }
    Ok(readings)
}

/// A command to publish to `device/<serial>/request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Pause,
    Resume,
    Stop,
    ChamberLight(bool),
    NozzleTarget(u16),
    BedTarget(u16),
}

impl Command {
    /// The JSON payload the printer expects on `device/<serial>/request`.
    pub fn payload(self, sequence_id: u64) -> String {
        let seq = sequence_id.to_string();
        match self {
            Command::Pause => json!({
                "print": { "sequence_id": seq, "command": "pause", "param": "" }
            }),
            Command::Resume => json!({
                "print": { "sequence_id": seq, "command": "resume", "param": "" }
            }),
            Command::Stop => json!({
                "print": { "sequence_id": seq, "command": "stop", "param": "" }
            }),
            Command::ChamberLight(on) => json!({
                "system": {
                    "sequence_id": seq,
                    "command": "ledctrl",
                    "led_node": "chamber_light",
                    "led_mode": if on { "on" } else { "off" },
                    "led_on_time": 500,
                    "led_off_time": 500,
                    "loop_times": 0,
                    "interval_time": 0,
                }
            }),
            Command::NozzleTarget(temp) => json!({
                "print": {
                    "sequence_id": seq,
                    "command": "gcode_line",
                    "param": format!("M104 S{temp}\n"),
                }
            }),
            Command::BedTarget(temp) => json!({
                "print": {
                    "sequence_id": seq,
                    "command": "gcode_line",
                    "param": format!("M140 S{temp}\n"),
                }
            }),
        }
        .to_string()
    }
}

/// Translates a service call into a printer command, enforcing safe bounds.
pub fn command(serial: &str, call: &ServiceCall) -> Result<Command, ServiceError> {
    let prefix = format!("{serial}-");
    let Some(suffix) = call.unique_id.as_str().strip_prefix(&prefix) else {
        return Err(ServiceError::failed("unknown printer entity"));
    };
    match (suffix, &call.service) {
        ("pause", Service::ButtonPress) => Ok(Command::Pause),
        ("resume", Service::ButtonPress) => Ok(Command::Resume),
        ("stop", Service::ButtonPress) => Ok(Command::Stop),
        ("chamber_light", Service::LightTurnOn(_)) => Ok(Command::ChamberLight(true)),
        ("chamber_light", Service::LightTurnOff) => Ok(Command::ChamberLight(false)),
        ("nozzle_target", Service::NumberSetValue(data)) => {
            if !data.value.is_finite() || !(0.0..=NOZZLE_TARGET_MAX).contains(&data.value) {
                return Err(ServiceError::failed(format!(
                    "nozzle target temperature must be between 0 and {NOZZLE_TARGET_MAX} °C"
                )));
            }
            Ok(Command::NozzleTarget(data.value.round() as u16))
        }
        ("bed_target", Service::NumberSetValue(data)) => {
            if !data.value.is_finite() || !(0.0..=BED_TARGET_MAX).contains(&data.value) {
                return Err(ServiceError::failed(format!(
                    "bed target temperature must be between 0 and {BED_TARGET_MAX} °C"
                )));
            }
            Ok(Command::BedTarget(data.value.round() as u16))
        }
        _ => Err(ServiceError::failed(
            "this printer entity does not support that command",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irori_types::{Context, ContextId, LightTurnOn, NumberSetValue, Origin, StateReport};

    /// The test host takes anything, so what is described and reported is checked here against
    /// the rules the core applies.
    #[test]
    fn what_is_described_and_reported_passes_the_cores_own_checks() {
        let mut status = Status::default();
        assert!(status.merge(
            br##"{"print":{"command":"push_status","gcode_state":"RUNNING","stg_cur":0,
            "mc_percent":40,"nozzle_temper":219.5,"nozzle_target_temper":220,"bed_temper":60.0,
            "bed_target_temper":60,"chamber_temper":35.0,"cooling_fan_speed":"15",
            "big_fan1_speed":"9","big_fan2_speed":"3","home_flag":8388608,
            "lights_report":[{"node":"chamber_light","mode":"on"}],
            "hms":[{"attr":50331904,"code":65543}],
            "ams":{"ams":[{"id":"0","humidity":"3","humidity_raw":"35","temp":"26.4",
            "dry_time":120,"tray":[{"id":"0","tray_type":"PLA","tray_color":"00AE42FF",
            "remain":80},{"id":"1"}]},{"id":"128","tray":[{"id":"0","tray_type":""}]}]}}}"##
        ));
        let described = describe("00TEST0000000001", &status).expect("described");
        described.device.validate().expect("a valid device");
        let readings = readings("00TEST0000000001", &status).expect("readings");
        assert_eq!(described.entities.len(), readings.len());
        let names: Vec<_> = described.entities.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names.iter().filter(|name| name.is_none()).count(), 1);
        let ht_slot = described
            .entities
            .iter()
            .find(|e| e.unique_id.as_str() == "00TEST0000000001-unit128-slot0")
            .expect("HT slot");
        assert_eq!(
            ht_slot.name.as_ref().map(Name::as_str),
            Some("Filament unit HT 1")
        );
        // A single-slot unit reporting a second slot names it apart from the first.
        assert_eq!(slot_name(128, 1), "Filament unit HT 1 slot 2");
        assert_eq!(slot_name(129, 0), "Filament unit HT 2");
        for (entity, (unique_id, state, attributes)) in described.entities.iter().zip(readings) {
            entity.validate().expect("a valid entity");
            assert_eq!(entity.unique_id, unique_id);
            let report = StateReport {
                unique_id,
                state,
                attributes,
                caused_by: None,
                replayed: false,
            };
            report.validate().expect("a valid report");
        }
    }

    #[test]
    fn commands_validate_bounds_and_build_mqtt_payloads() {
        let serial = "00TEST0000000001";
        let call = |suffix: &str, service: Service| ServiceCall {
            unique_id: UniqueId::try_from(format!("{serial}-{suffix}")).expect("id"),
            service,
            context: Context {
                id: ContextId::try_from("01K5B2Q9A1B2C3D4E5F6G7H8J9").expect("context"),
                parent_id: None,
                origin: Origin::System,
            },
        };
        assert_eq!(
            command(serial, &call("pause", Service::ButtonPress)).expect("pause"),
            Command::Pause
        );
        assert_eq!(
            command(serial, &call("resume", Service::ButtonPress)).expect("resume"),
            Command::Resume
        );
        assert_eq!(
            command(serial, &call("stop", Service::ButtonPress)).expect("stop"),
            Command::Stop
        );
        assert_eq!(
            command(
                serial,
                &call(
                    "chamber_light",
                    Service::LightTurnOn(LightTurnOn::default())
                )
            )
            .expect("light on"),
            Command::ChamberLight(true)
        );
        assert_eq!(
            command(serial, &call("chamber_light", Service::LightTurnOff)).expect("light off"),
            Command::ChamberLight(false)
        );
        assert_eq!(
            command(
                serial,
                &call(
                    "nozzle_target",
                    Service::NumberSetValue(NumberSetValue { value: 219.6 })
                )
            )
            .expect("nozzle"),
            Command::NozzleTarget(220)
        );
        assert_eq!(
            command(
                serial,
                &call(
                    "bed_target",
                    Service::NumberSetValue(NumberSetValue { value: 60.0 })
                )
            )
            .expect("bed"),
            Command::BedTarget(60)
        );
        // Out-of-bounds targets are refused.
        assert!(
            command(
                serial,
                &call(
                    "nozzle_target",
                    Service::NumberSetValue(NumberSetValue { value: 301.0 })
                )
            )
            .is_err()
        );
        assert!(
            command(
                serial,
                &call(
                    "bed_target",
                    Service::NumberSetValue(NumberSetValue { value: 121.0 })
                )
            )
            .is_err()
        );
        assert!(
            command(
                serial,
                &call(
                    "bed_target",
                    Service::NumberSetValue(NumberSetValue { value: -1.0 })
                )
            )
            .is_err()
        );
        // Payloads match Bambu's local MQTT format.
        let pause: serde_json::Value =
            serde_json::from_str(&Command::Pause.payload(7)).expect("json");
        assert_eq!(pause["print"]["command"], "pause");
        assert_eq!(pause["print"]["sequence_id"], "7");
        let light: serde_json::Value =
            serde_json::from_str(&Command::ChamberLight(true).payload(8)).expect("json");
        assert_eq!(light["system"]["command"], "ledctrl");
        assert_eq!(light["system"]["led_node"], "chamber_light");
        assert_eq!(light["system"]["led_mode"], "on");
        let nozzle: serde_json::Value =
            serde_json::from_str(&Command::NozzleTarget(220).payload(9)).expect("json");
        assert_eq!(nozzle["print"]["command"], "gcode_line");
        assert_eq!(nozzle["print"]["param"], "M104 S220\n");
        let bed: serde_json::Value =
            serde_json::from_str(&Command::BedTarget(60).payload(10)).expect("json");
        assert_eq!(bed["print"]["command"], "gcode_line");
        assert_eq!(bed["print"]["param"], "M140 S60\n");
    }
}
