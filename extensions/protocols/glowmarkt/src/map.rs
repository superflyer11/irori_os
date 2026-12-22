//! Maps Glowmarkt virtual entities and energy resources to Irori devices, entities, and hourly
//! summaries.

use irori_protocol::PastHour;
use irori_types::{
    Capabilities, DeviceDescription, EntityDescription, Name, ObjectId, SensorCapabilities,
    SensorClass, SensorState, SensorValue, SensorValueType, State, StateClass, StateReport,
    Timestamp, UniqueId,
};

use crate::cloud::{HourlyReading, Resource, VirtualEntity};

/// Supported whole-house fuel meters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fuel {
    Electricity,
    Gas,
}

impl Fuel {
    /// Recognises a Glowmarkt resource classifier for whole-house energy consumption in kWh.
    pub fn from_resource(resource: &Resource) -> Option<Self> {
        if !resource.active {
            return None;
        }
        // Only map kWh energy resources (Glowmarkt's `electricity.consumption` and
        // `gas.consumption` report in kWh; if a resource explicitly reports another unit such as
        // `pence` or `m3`, leave it out rather than mislabelling its unit).
        if let Some(unit) = resource.base_unit.as_deref()
            && !unit.eq_ignore_ascii_case("kwh")
        {
            return None;
        }
        match resource.classifier.as_str() {
            "electricity.consumption" => Some(Fuel::Electricity),
            "gas.consumption" => Some(Fuel::Gas),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Fuel::Electricity => "electricity",
            Fuel::Gas => "gas",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Fuel::Electricity => "Electricity",
            Fuel::Gas => "Gas",
        }
    }
}

/// Stable entity `unique_id` for one fuel on one virtual entity.
pub fn entity_unique_id(ve_id: &str, fuel: Fuel) -> Result<UniqueId, String> {
    UniqueId::try_from(format!("{ve_id}_{}", fuel.key())).map_err(|e| e.to_string())
}

/// Builds a [`DeviceDescription`] for one Glowmarkt virtual entity.
pub fn device_description(ve: &VirtualEntity) -> Result<DeviceDescription, String> {
    let unique_id = UniqueId::try_from(ve.id.as_str()).map_err(|e| e.to_string())?;
    let name = Name::try_from(ve.name.as_str())
        .unwrap_or_else(|_| Name::try_from("Smart meter").expect("fallback name is valid"));
    let source = ve
        .resources
        .iter()
        .find_map(|r| r.data_source_type.as_deref())
        .unwrap_or("DCC");
    Ok(DeviceDescription {
        unique_id,
        name,
        manufacturer: Some("Hildebrand Glow".to_owned()),
        model: Some(format!("UK Smart Meter ({source})")),
        sw_version: None,
        hw_version: None,
        serial_number: None,
        suggested_area: None,
        via_device_unique_id: None,
        connections: Vec::new(),
    })
}

/// Builds an [`EntityDescription`] for one electricity or gas energy sensor (`kWh`).
pub fn entity_description(ve_id: &str, fuel: Fuel) -> Result<EntityDescription, String> {
    let unique_id = entity_unique_id(ve_id, fuel)?;
    let device_unique_id = UniqueId::try_from(ve_id).map_err(|e| e.to_string())?;
    let name = Name::try_from(fuel.display_name()).map_err(|e| e.to_string())?;
    let suggested_object_id = ObjectId::try_from(fuel.key()).ok();
    Ok(EntityDescription {
        unique_id,
        name: Some(name),
        device_unique_id: Some(device_unique_id),
        suggested_object_id,
        capabilities: Capabilities::Sensor(SensorCapabilities {
            value_type: SensorValueType::Number,
            device_class: Some(SensorClass::Energy),
            unit: Some("kWh".to_owned()),
            state_class: Some(StateClass::TotalIncreasing),
            options: Vec::new(),
        }),
        entity_category: None,
        description: None,
        table: None,
    })
}

/// Converts Glowmarkt hourly readings into Irori [`PastHour`] entries, each stamped at the hour
/// it belongs to (rounded to Wh precision, 3 decimal places).
pub fn to_past_hours(readings: &[HourlyReading]) -> Vec<PastHour> {
    readings
        .iter()
        .filter_map(|reading| {
            let secs = i64::try_from(reading.timestamp).ok()?;
            let ts = jiff::Timestamp::from_second(secs).ok()?;
            Some(PastHour {
                start: Timestamp::from_jiff(ts),
                value: round_kwh(reading.kwh),
                min: None,
                max: None,
            })
        })
        .collect()
}

/// Computes today's cumulative energy consumption (UTC day containing `now_secs`) from a set of
/// hourly readings. Returns `None` if `readings` is empty.
pub fn today_total_kwh(readings: &[HourlyReading], now_secs: u64) -> Option<f64> {
    if readings.is_empty() {
        return None;
    }
    let day_start = now_secs - (now_secs % 86_400);
    let day_end = day_start.saturating_add(86_400);
    let total: f64 = readings
        .iter()
        .filter(|r| r.timestamp >= day_start && r.timestamp < day_end)
        .map(|r| r.kwh)
        .sum();
    Some(round_kwh(total))
}

/// Builds a [`StateReport`] for an energy sensor's current value in kWh.
pub fn state_report(unique_id: UniqueId, kwh: Option<f64>) -> StateReport {
    StateReport {
        unique_id,
        state: kwh.map(|value| {
            State::Sensor(SensorState {
                value: SensorValue::Number(round_kwh(value)),
            })
        }),
        attributes: Default::default(),
        caused_by: None,
        replayed: false,
    }
}

fn round_kwh(value: f64) -> f64 {
    (value * 1_000.0).round() / 1_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource(classifier: &str, unit: Option<&str>, active: bool) -> Resource {
        Resource {
            id: "res-1".into(),
            name: classifier.into(),
            classifier: classifier.into(),
            base_unit: unit.map(ToOwned::to_owned),
            active,
            data_source_type: Some("DCC".into()),
        }
    }

    #[test]
    fn maps_only_active_kwh_electricity_and_gas_consumption() {
        assert_eq!(
            Fuel::from_resource(&resource("electricity.consumption", Some("kWh"), true)),
            Some(Fuel::Electricity)
        );
        assert_eq!(
            Fuel::from_resource(&resource("gas.consumption", Some("kWh"), true)),
            Some(Fuel::Gas)
        );
        assert_eq!(
            Fuel::from_resource(&resource(
                "electricity.consumption.cost",
                Some("pence"),
                true
            )),
            None
        );
        assert_eq!(
            Fuel::from_resource(&resource("gas.consumption", Some("m3"), true)),
            None
        );
        assert_eq!(
            Fuel::from_resource(&resource("electricity.consumption", Some("kWh"), false)),
            None
        );
    }

    #[test]
    fn today_total_sums_only_current_utc_day() {
        let day_start = 1_735_689_600u64; // 2025-01-01T00:00:00Z
        let readings = vec![
            HourlyReading {
                timestamp: day_start - 3600, // yesterday
                kwh: 2.5,
            },
            HourlyReading {
                timestamp: day_start,
                kwh: 0.42,
            },
            HourlyReading {
                timestamp: day_start + 3600,
                kwh: 0.355,
            },
        ];
        assert_eq!(today_total_kwh(&readings, day_start + 7200), Some(0.775));
    }
}
