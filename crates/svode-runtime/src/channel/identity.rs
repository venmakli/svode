//! Conversions at the boundary between the native identity store and the channel.
use svode_core::runtime::identity as domain;
use svode_protocol as wire;

pub fn machine(value: &domain::MachineIdentity) -> wire::MachineIdentity {
    wire::MachineIdentity {
        id: value.id,
        name: value.name.clone(),
    }
}

pub fn caller(value: domain::CallerIdentity) -> wire::CallerIdentity {
    wire::CallerIdentity {
        participant_id: value.participant_id,
        device_id: value.device_id,
    }
}

pub fn device(value: domain::DeviceIdentity) -> wire::DeviceIdentity {
    wire::DeviceIdentity {
        id: value.id,
        name: value.name,
    }
}

pub fn native_device(value: wire::DeviceIdentity) -> domain::DeviceIdentity {
    domain::DeviceIdentity {
        id: value.id,
        name: value.name,
    }
}

pub fn profile(value: domain::ParticipantProfile) -> wire::ParticipantProfile {
    wire::ParticipantProfile {
        name: value.name,
        email: value.email,
    }
}

pub fn native_profile(value: wire::ParticipantProfile) -> domain::ParticipantProfile {
    domain::ParticipantProfile {
        name: value.name,
        email: value.email,
    }
}

pub fn snapshot(value: domain::ProfileSnapshot) -> wire::ProfileSnapshot {
    wire::ProfileSnapshot {
        participant_id: value.participant_id,
        profile: value.profile.map(profile),
        revision: value.revision,
    }
}

pub fn native_snapshot(value: wire::ProfileSnapshot) -> domain::ProfileSnapshot {
    domain::ProfileSnapshot {
        participant_id: value.participant_id,
        profile: value.profile.map(native_profile),
        revision: value.revision,
    }
}

pub fn mutation(value: domain::ProfileMutation) -> wire::ProfileMutation {
    match value {
        domain::ProfileMutation::Saved { canonical } => wire::ProfileMutation::Saved {
            canonical: snapshot(canonical),
        },
        domain::ProfileMutation::Conflict { canonical } => wire::ProfileMutation::Conflict {
            canonical: snapshot(canonical),
        },
    }
}

pub fn native_mutation(value: wire::ProfileMutation) -> domain::ProfileMutation {
    match value {
        wire::ProfileMutation::Saved { canonical } => domain::ProfileMutation::Saved {
            canonical: native_snapshot(canonical),
        },
        wire::ProfileMutation::Conflict { canonical } => domain::ProfileMutation::Conflict {
            canonical: native_snapshot(canonical),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::to_value;
    use uuid::Uuid;

    #[test]
    fn wire_identity_preserves_native_fields_and_profile_outcomes() {
        let id = Uuid::new_v4();
        let actor = domain::CallerIdentity {
            participant_id: Uuid::new_v4(),
            device_id: id,
        };
        let host = domain::MachineIdentity {
            id: Uuid::new_v4(),
            name: "host".into(),
        };
        let local = domain::DeviceIdentity {
            id,
            name: "desktop".into(),
        };
        assert_eq!(to_value(caller(actor)).unwrap(), to_value(actor).unwrap());
        assert_eq!(to_value(machine(&host)).unwrap(), to_value(host).unwrap());
        let client = device(local.clone());
        assert_eq!(to_value(&client).unwrap(), to_value(&local).unwrap());
        assert_eq!(native_device(client), local);

        let canonical = domain::ProfileSnapshot {
            participant_id: actor.participant_id,
            profile: Some(domain::ParticipantProfile {
                name: "Owner".into(),
                email: "owner@example.test".into(),
            }),
            revision: Uuid::new_v4(),
        };
        for result in [
            domain::ProfileMutation::Saved {
                canonical: canonical.clone(),
            },
            domain::ProfileMutation::Conflict { canonical },
        ] {
            let encoded = mutation(result.clone());
            assert_eq!(to_value(&encoded).unwrap(), to_value(&result).unwrap());
            assert_eq!(native_mutation(encoded), result);
        }
    }
}
