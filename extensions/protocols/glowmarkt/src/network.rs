//! Network map for Hildebrand Glow (`docs/specs/protocols.md` §6.8): Irori reaches Glowmarkt's
//! cloud over the internet, which in turn reads each home's smart meter via DCC.

use irori_types::{Network, NetworkLink, NetworkMedium, NetworkNode, NetworkRole, UniqueId};

use crate::cloud::VirtualEntity;

const IRORI: &str = "irori";
const CLOUD: &str = "cloud";

pub fn draw<'a>(entities: impl IntoIterator<Item = &'a VirtualEntity>) -> Network {
    let node = |id: &str, name: &str, role, medium| NetworkNode {
        id: id.to_owned(),
        name: name.to_owned(),
        role,
        medium,
        device_unique_id: None,
        detail: None,
        host: None,
    };
    let mut nodes = vec![
        node(IRORI, "Irori", NetworkRole::Controller, None),
        node(
            CLOUD,
            "Hildebrand Glow",
            NetworkRole::Cloud,
            Some(NetworkMedium::Internet),
        ),
    ];
    let mut links = vec![NetworkLink {
        from: CLOUD.to_owned(),
        to: IRORI.to_owned(),
        medium: Some(NetworkMedium::Internet),
        quality: None,
        reading: None,
        detail: None,
    }];
    for ve in entities {
        let Ok(unique_id) = UniqueId::try_from(ve.id.as_str()) else {
            continue;
        };
        let id = format!("ve_{}", ve.id);
        let source = ve
            .resources
            .iter()
            .find_map(|r| r.data_source_type.as_deref())
            .unwrap_or("DCC");
        nodes.push(NetworkNode {
            device_unique_id: Some(unique_id),
            detail: Some(format!("UK Smart Meter ({source})")),
            ..node(
                &id,
                &ve.name,
                NetworkRole::Device,
                Some(NetworkMedium::Internet),
            )
        });
        links.push(NetworkLink {
            from: id,
            to: CLOUD.to_owned(),
            medium: Some(NetworkMedium::Internet),
            quality: None,
            reading: Some(source.to_owned()),
            detail: None,
        });
    }
    Network {
        name: Some("Hildebrand Glow".to_owned()),
        detail: Some("Via Glowmarkt cloud (UK DCC)".to_owned()),
        scanned_at: None,
        nodes,
        links,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::Resource;

    #[test]
    fn draws_valid_network_map() {
        let ve = VirtualEntity {
            id: "ve-1".into(),
            name: "Home".into(),
            postal_code: Some("SW1A 1AA".into()),
            resources: vec![Resource {
                id: "elec-1".into(),
                name: "electricity consumption".into(),
                classifier: "electricity.consumption".into(),
                base_unit: Some("kWh".into()),
                active: true,
                data_source_type: Some("DCC".into()),
            }],
        };
        let map = draw([&ve]);
        map.validate().expect("valid network map");
        assert_eq!(map.nodes.len(), 3);
        assert_eq!(map.links.len(), 2);
    }
}
