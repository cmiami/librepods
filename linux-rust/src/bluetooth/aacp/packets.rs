use super::{
    AACPManager, ControlCommandIdentifiers, ProximityKeyType, Result, opcodes, reversed_mac_bytes,
};

impl AACPManager {
    pub async fn send_notification_request(&self) -> Result<()> {
        let opcode = [opcodes::REQUEST_NOTIFICATIONS, 0x00];
        let data = [0xFF, 0xFF, 0xFF, 0xFF];
        let packet = [opcode.as_slice(), data.as_slice()].concat();
        self.send_data_packet(&packet).await
    }

    pub async fn send_set_feature_flags_packet(&self) -> Result<()> {
        let opcode = [opcodes::SET_FEATURE_FLAGS, 0x00];
        // Established cross-platform LibrePods capability mask. Avoid advertising unknown bits.
        const FEATURE_FLAGS: [u8; 8] = [0xD7, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let data = FEATURE_FLAGS;
        let packet = [opcode.as_slice(), data.as_slice()].concat();
        self.send_data_packet(&packet).await
    }

    pub async fn send_handshake(&self) -> Result<()> {
        let packet = [
            0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        self.send_packet(&packet).await
    }

    pub async fn send_proximity_keys_request(
        &self,
        key_types: Vec<ProximityKeyType>,
    ) -> Result<()> {
        if key_types.is_empty() {
            return Err(invalid_input("at least one proximity key type is required"));
        }
        let mut unique_types = std::collections::HashSet::with_capacity(key_types.len());
        if !key_types
            .iter()
            .all(|key_type| unique_types.insert(*key_type))
        {
            return Err(invalid_input("duplicate proximity key type"));
        }
        let opcode = [opcodes::PROXIMITY_KEYS_REQ, 0x00];
        let data = vec![
            key_types.iter().fold(0u8, |acc, kt| acc | (*kt as u8)),
            0x00,
        ];
        let packet = [opcode.as_slice(), data.as_slice()].concat();
        self.send_data_packet(&packet).await
    }

    pub async fn send_rename_packet(&self, name: &str) -> Result<()> {
        let packet = build_rename_packet(name)?;
        self.send_data_packet(&packet).await
    }

    pub async fn send_control_command(
        &self,
        identifier: ControlCommandIdentifiers,
        value: &[u8],
    ) -> Result<()> {
        let packet = build_control_command_packet(identifier, value)?;
        self.send_data_packet(&packet).await
    }

    /// Enables double- and triple-stem press reports. Callers must keep this opt-in
    /// because some desktops already translate the same presses through AVRCP.
    pub async fn enable_stem_track_controls(&self) -> Result<()> {
        self.send_control_command(ControlCommandIdentifiers::StemConfig, &[0x06])
            .await
    }

    async fn send_smart_routing_packet(
        &self,
        target_mac: &str,
        capacity: usize,
        build_payload: impl FnOnce(&mut Vec<u8>),
    ) -> Result<()> {
        let opcode = [opcodes::SMART_ROUTING, 0x00];
        let mut buffer = Vec::with_capacity(capacity);
        let Some(target_mac_bytes) = reversed_mac_bytes(target_mac) else {
            return Err(bluer::Error::from(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid target MAC address",
            )));
        };
        buffer.extend_from_slice(&target_mac_bytes);
        build_payload(&mut buffer);
        if buffer.len() > capacity {
            return Err(bluer::Error::from(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "smart-routing payload exceeded its fixed wire schema",
            )));
        }
        while buffer.len() < capacity {
            buffer.push(0x00);
        }
        let packet = [opcode.as_slice(), buffer.as_slice()].concat();
        self.send_data_packet(&packet).await
    }

    pub async fn send_media_information_new_device(
        &self,
        self_mac_address: &str,
        target_mac_address: &str,
    ) -> Result<()> {
        validate_mac_string(self_mac_address)?;
        let self_mac = self_mac_address.to_owned();
        self.send_smart_routing_packet(target_mac_address, 114, |buf| {
            buf.extend_from_slice(&[0x6A, 0x00]);
            buf.extend_from_slice(&[0x01, 0xE5, 0x4A]);
            buf.extend_from_slice(b"playingApp");
            buf.push(0x42);
            buf.extend_from_slice(b"NA");
            buf.push(0x52);
            buf.extend_from_slice(b"hostStreamingState");
            buf.push(0x42);
            buf.extend_from_slice(b"NO");
            buf.push(0x49);
            buf.extend_from_slice(b"btAddress");
            buf.push(0x51);
            buf.extend_from_slice(self_mac.as_bytes());
            buf.push(0x46);
            buf.extend_from_slice(b"btName");
            buf.push(0x45);
            buf.extend_from_slice(b"Linux");
            buf.push(0x58);
            buf.extend_from_slice(b"otherDevice");
            buf.extend_from_slice(b"AudioCategory");
            buf.extend_from_slice(&[0x30, 0x64]);
        })
        .await
    }

    pub async fn send_hijack_request(&self, target_mac_address: &str) -> Result<()> {
        self.send_smart_routing_packet(target_mac_address, 106, |buf| {
            buf.extend_from_slice(&[0x62, 0x00]);
            buf.extend_from_slice(&[0x01, 0xE5]);
            buf.push(0x4A);
            buf.extend_from_slice(b"localscore");
            buf.extend_from_slice(&[0x30, 0x64]);
            buf.push(0x46);
            buf.extend_from_slice(b"reason");
            buf.push(0x48);
            buf.extend_from_slice(b"Hijackv2");
            buf.push(0x51);
            buf.extend_from_slice(b"audioRoutingScore");
            buf.extend_from_slice(&[0x31, 0x2D, 0x01, 0x5F]);
            buf.extend_from_slice(b"audioRoutingSetOwnershipToFalse");
            buf.push(0x01);
            buf.push(0x4B);
            buf.extend_from_slice(b"remotescore");
            buf.push(0xA5);
        })
        .await
    }

    pub async fn send_media_information(
        &self,
        self_mac_address: &str,
        target_mac_address: &str,
        streaming_state: bool,
    ) -> Result<()> {
        validate_mac_string(self_mac_address)?;
        let self_mac = self_mac_address.to_owned();
        self.send_smart_routing_packet(target_mac_address, 138, |buf| {
            buf.extend_from_slice(&[0x82, 0x00]);
            buf.extend_from_slice(&[0x01, 0xE5, 0x4A]);
            buf.extend_from_slice(b"PlayingApp");
            buf.push(0x42);
            buf.extend_from_slice(b"NA");
            buf.push(0x52);
            buf.extend_from_slice(b"HostStreamingState");
            buf.push(0x42);
            buf.extend_from_slice(if streaming_state { b"YES" } else { b"NO" });
            buf.push(0x49);
            buf.extend_from_slice(b"btAddress");
            buf.push(0x51);
            buf.extend_from_slice(self_mac.as_bytes());
            buf.extend_from_slice(b"btName");
            buf.push(0x45);
            buf.extend_from_slice(b"Linux");
            buf.push(0x58);
            buf.extend_from_slice(b"otherDevice");
            buf.extend_from_slice(b"AudioCategory");
            buf.extend_from_slice(&[0x31, 0x2D, 0x01]);
        })
        .await
    }

    pub async fn send_smart_routing_show_ui(&self, target_mac_address: &str) -> Result<()> {
        self.send_smart_routing_packet(target_mac_address, 134, |buf| {
            buf.extend_from_slice(&[0x7E, 0x00]);
            buf.extend_from_slice(&[0x01, 0xE6, 0x5B]);
            buf.extend_from_slice(b"SmartRoutingKeyShowNearbyUI");
            buf.push(0x01);
            buf.push(0x4A);
            buf.extend_from_slice(b"localscore");
            buf.extend_from_slice(&[0x31, 0x2D]);
            buf.push(0x01);
            buf.push(0x46);
            buf.extend_from_slice(b"reasonHhijackv2");
            buf.push(0x51);
            buf.extend_from_slice(b"audioRoutingScore");
            buf.push(0xA2);
            buf.push(0x5F);
            buf.extend_from_slice(b"audioRoutingSetOwnershipToFalse");
            buf.push(0x01);
            buf.push(0x4B);
            buf.extend_from_slice(b"remotescore");
            buf.push(0xA2);
        })
        .await
    }

    #[allow(dead_code)]
    pub async fn send_hijack_reversed(&self, target_mac_address: &str) -> Result<()> {
        self.send_smart_routing_packet(target_mac_address, 97, |buf| {
            buf.extend_from_slice(&[0x59, 0x00]);
            buf.extend_from_slice(&[0x01, 0xE3]);
            buf.push(0x5F);
            buf.extend_from_slice(b"audioRoutingSetOwnershipToFalse");
            buf.push(0x01);
            buf.push(0x59);
            buf.extend_from_slice(b"audioRoutingShowReverseUI");
            buf.push(0x01);
            buf.push(0x46);
            buf.extend_from_slice(b"reason");
            buf.push(0x53);
            buf.extend_from_slice(b"ReverseBannerTapped");
        })
        .await
    }

    pub async fn send_add_tipi_device(
        &self,
        self_mac_address: &str,
        target_mac_address: &str,
    ) -> Result<()> {
        validate_mac_string(self_mac_address)?;
        let self_mac = self_mac_address.to_owned();
        self.send_smart_routing_packet(target_mac_address, 88, |buf| {
            buf.extend_from_slice(&[0x50, 0x00]);
            buf.extend_from_slice(&[0x01, 0xE5]);
            buf.extend_from_slice(&[0x48, 0x69]);
            buf.extend_from_slice(b"idleTime");
            buf.extend_from_slice(&[0x08, 0x47]);
            buf.extend_from_slice(b"newTipi");
            buf.extend_from_slice(&[0x01, 0x49]);
            buf.extend_from_slice(b"btAddress");
            buf.push(0x51);
            buf.extend_from_slice(self_mac.as_bytes());
            buf.push(0x46);
            buf.extend_from_slice(b"btName");
            buf.push(0x45);
            buf.extend_from_slice(b"Linux");
            buf.push(0x50);
            buf.extend_from_slice(b"nearbyAudioScore");
            buf.push(0x0E);
        })
        .await
    }

    pub async fn send_notification_registration(&self) -> Result<()> {
        self.send_data_packet(&[0x29, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])
            .await
    }
}

fn build_rename_packet(name: &str) -> Result<Vec<u8>> {
    if name.is_empty() {
        return Err(invalid_input("AirPods name cannot be empty"));
    }
    if name.as_bytes().contains(&0) {
        return Err(invalid_input("AirPods name cannot contain a NUL byte"));
    }
    let name_bytes = name.as_bytes();
    let size = u8::try_from(name_bytes.len()).map_err(|_| {
        bluer::Error::from(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Rename payload exceeds the one-byte protocol length",
        ))
    })?;
    let mut packet = Vec::with_capacity(6 + name_bytes.len());
    packet.extend_from_slice(&[opcodes::RENAME, 0x00, 0x01, size, 0x00]);
    packet.extend_from_slice(name_bytes);
    Ok(packet)
}

fn build_control_command_packet(
    identifier: ControlCommandIdentifiers,
    value: &[u8],
) -> Result<Vec<u8>> {
    if value.len() > 4 {
        return Err(invalid_input(
            "control-command values are limited to four bytes",
        ));
    }
    let mut packet = vec![opcodes::CONTROL_COMMAND, 0x00, identifier as u8];
    packet.extend((0..4).map(|index| value.get(index).copied().unwrap_or(0)));
    Ok(packet)
}

fn invalid_input(message: &'static str) -> bluer::Error {
    bluer::Error::from(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

fn validate_mac_string(mac: &str) -> Result<()> {
    if super::parse_mac_bytes(mac).is_some() {
        Ok(())
    } else {
        Err(invalid_input("MAC address must contain exactly six octets"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_packet_matches_upstream_wire_vector() {
        assert_eq!(
            build_rename_packet("Pods").expect("rename packet"),
            [0x1A, 0x00, 0x01, 0x04, 0x00, b'P', b'o', b'd', b's']
        );
    }

    #[test]
    fn rename_packet_rejects_unrepresentable_name_length() {
        let name = "x".repeat(256);
        assert!(build_rename_packet(&name).is_err());
    }

    #[test]
    fn stem_track_control_packet_matches_wire_vector() {
        assert_eq!(
            build_control_command_packet(ControlCommandIdentifiers::StemConfig, &[0x06])
                .expect("stem packet"),
            [0x09, 0x00, 0x39, 0x06, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn strict_builders_reject_ambiguous_or_truncated_inputs() {
        assert!(build_rename_packet("").is_err());
        assert!(build_rename_packet("bad\0name").is_err());
        assert!(
            build_control_command_packet(ControlCommandIdentifiers::StemConfig, &[0; 5]).is_err()
        );
    }
}
