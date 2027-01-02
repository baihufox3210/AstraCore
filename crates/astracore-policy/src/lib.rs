//! Authorization for operations requested through the astra daemon.
//!
//! The socket's file mode is the first gate; this policy is checked again per request
//! using the peer's kernel-reported credentials.
#![forbid(unsafe_code)]
use serde::{Deserialize, Serialize};
use std::fmt;

/// Write permissions for one class of clients. An explicitly supplied empty list
/// allows reads and previews only. Profile activation may select existing curves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WritePermission {
    Lighting,
    Profiles,
    FanPresets,
    FanSetup,
}

impl WritePermission {
    pub fn all() -> Vec<Self> {
        vec![
            Self::Lighting,
            Self::Profiles,
            Self::FanPresets,
            Self::FanSetup,
        ]
    }
}

/// Kernel-reported identity of a connected client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub uid: u32,
    /// Primary and supplementary group IDs.
    pub groups: Vec<u32>,
    /// The user has an active local login session (as tracked by systemd-logind).
    pub active_session: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Read daemon, restore and fan-curve status.
    ReadStatus,
    /// Resolve a lighting plan without writing hardware.
    PreviewLighting,
    /// Write lighting and record it for restoration at boot.
    SetLighting,
    /// Reapply the recorded lighting state.
    RestoreLighting,
    /// Read live CPU, temperature, fan and power readings.
    ReadTelemetry,
    /// Resolve a CPU profile without writing hardware.
    PreviewProfile,
    /// Apply a CPU profile (governor, EPP, boost, fan preset) and record it for boot.
    SetProfile,
    /// Validate a fan preset without saving it.
    PreviewFanPreset,
    /// Save or delete a fan preset; it drives the fans at once when the profile uses it.
    SetFanPreset,
    DetectFans,
    SetFanRole,
    ResetFans,
}

impl Operation {
    pub fn write_permission(self) -> Option<WritePermission> {
        match self {
            Self::SetLighting | Self::RestoreLighting => Some(WritePermission::Lighting),
            Self::SetProfile => Some(WritePermission::Profiles),
            Self::SetFanPreset => Some(WritePermission::FanPresets),
            Self::SetFanRole | Self::DetectFans | Self::ResetFans => {
                Some(WritePermission::FanSetup)
            }
            Self::ReadStatus
            | Self::ReadTelemetry
            | Self::PreviewLighting
            | Self::PreviewProfile
            | Self::PreviewFanPreset => None,
        }
    }

    pub fn writes_hardware(self) -> bool {
        self.write_permission().is_some()
    }

    fn describe(self) -> &'static str {
        match self {
            Self::ReadStatus => "read daemon status",
            Self::PreviewLighting => "preview lighting",
            Self::SetLighting => "set lighting",
            Self::RestoreLighting => "restore lighting",
            Self::ReadTelemetry => "read live telemetry",
            Self::PreviewProfile => "preview a CPU profile",
            Self::SetProfile => "set the CPU profile",
            Self::PreviewFanPreset => "preview a fan preset",
            Self::SetFanPreset => "change fan curves",
            Self::DetectFans => "run fan detection",
            Self::SetFanRole => "change a fan role",
            Self::ResetFans => "reset fans",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub uid: u32,
    pub operation: Operation,
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "uid {} is not allowed to {}; check session and group permissions",
            self.uid,
            self.operation.describe()
        )
    }
}

impl std::error::Error for Denied {}

/// Root and the daemon owner have full access. Group and active-session
/// permissions are additive. Other callers cannot even preview operations.
#[derive(Debug, Clone)]
pub struct Policy {
    owner_uid: u32,
    client_gid: Option<u32>,
    allow_active_sessions: bool,
    group_writes: Vec<WritePermission>,
    session_writes: Vec<WritePermission>,
}

impl Policy {
    pub fn new(owner_uid: u32, client_gid: Option<u32>, allow_active_sessions: bool) -> Self {
        Self {
            owner_uid,
            client_gid,
            allow_active_sessions,
            group_writes: WritePermission::all(),
            session_writes: WritePermission::all(),
        }
    }

    pub fn with_writes(
        mut self,
        group: Vec<WritePermission>,
        session: Vec<WritePermission>,
    ) -> Self {
        self.group_writes = group;
        self.session_writes = session;
        self
    }

    pub fn authorize(&self, caller: &Caller, operation: Operation) -> Result<(), Denied> {
        let trusted = caller.uid == 0 || caller.uid == self.owner_uid;
        let member = self
            .client_gid
            .is_some_and(|gid| caller.groups.contains(&gid));
        let seated = self.allow_active_sessions && caller.active_session;
        let allowed = |writes: &[WritePermission]| {
            operation
                .write_permission()
                .is_none_or(|permission| writes.contains(&permission))
        };
        if trusted
            || (member && allowed(&self.group_writes))
            || (seated && allowed(&self.session_writes))
        {
            Ok(())
        } else {
            Err(Denied {
                uid: caller.uid,
                operation,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(uid: u32, groups: &[u32]) -> Caller {
        Caller {
            uid,
            groups: groups.to_vec(),
            active_session: false,
        }
    }

    #[test]
    fn restricted_writes_are_additive_and_preserve_reads() {
        let policy = Policy::new(42, Some(963), true).with_writes(
            vec![WritePermission::Profiles],
            vec![WritePermission::Lighting],
        );
        let mut user = Caller {
            active_session: true,
            ..caller(1000, &[1000])
        };
        for op in [
            Operation::ReadTelemetry,
            Operation::ReadStatus,
            Operation::PreviewProfile,
            Operation::PreviewFanPreset,
            Operation::PreviewLighting,
            Operation::RestoreLighting,
        ] {
            assert!(policy.authorize(&user, op).is_ok());
        }
        assert!(policy.authorize(&user, Operation::SetProfile).is_err());
        user.groups.push(963);
        assert!(policy.authorize(&user, Operation::SetProfile).is_ok());
        assert!(policy.authorize(&user, Operation::SetLighting).is_ok());
        for op in [
            Operation::ResetFans,
            Operation::DetectFans,
            Operation::SetFanRole,
            Operation::SetFanPreset,
        ] {
            assert!(policy.authorize(&user, op).is_err());
            for uid in [0, 42] {
                assert!(policy.authorize(&caller(uid, &[]), op).is_ok());
            }
        }
        user.active_session = false;
        assert!(policy.authorize(&user, Operation::SetLighting).is_err());
    }

    #[test]
    fn active_local_sessions_are_allowed_only_when_enabled() {
        let seated = Caller {
            active_session: true,
            ..caller(1000, &[1000])
        };
        assert!(
            Policy::new(0, None, true)
                .authorize(&seated, Operation::SetLighting)
                .is_ok()
        );
        assert!(
            Policy::new(0, None, false)
                .authorize(&seated, Operation::SetLighting)
                .is_err()
        );
        assert!(
            Policy::new(0, None, true)
                .authorize(&caller(1000, &[1000]), Operation::SetLighting)
                .is_err()
        );
    }

    #[test]
    fn root_owner_and_group_members_are_allowed() {
        let policy = Policy::new(0, Some(963), false);
        assert!(
            policy
                .authorize(&caller(0, &[0]), Operation::SetLighting)
                .is_ok()
        );
        assert!(
            policy
                .authorize(&caller(1000, &[1000, 963]), Operation::SetLighting)
                .is_ok()
        );
        let denied = policy
            .authorize(&caller(1001, &[1001]), Operation::RestoreLighting)
            .unwrap_err();
        assert!(denied.to_string().contains("uid 1001"));
        assert!(Operation::SetLighting.writes_hardware());
        assert!(!Operation::PreviewLighting.writes_hardware());
        assert!(Operation::SetProfile.writes_hardware());
        assert!(Operation::SetFanPreset.writes_hardware());
        assert!(!Operation::PreviewFanPreset.writes_hardware());
        assert!(!Operation::PreviewProfile.writes_hardware());
        assert!(!Operation::ReadTelemetry.writes_hardware());
        let denied = policy
            .authorize(&caller(1001, &[1001]), Operation::SetProfile)
            .unwrap_err();
        assert!(denied.to_string().contains("set the CPU profile"));
    }

    #[test]
    fn without_a_client_group_only_trusted_users_are_allowed() {
        let policy = Policy::new(1000, None, false);
        assert!(
            policy
                .authorize(&caller(1000, &[1000]), Operation::SetLighting)
                .is_ok()
        );
        assert!(
            policy
                .authorize(&caller(1001, &[1001]), Operation::ReadStatus)
                .is_err()
        );
    }
}
