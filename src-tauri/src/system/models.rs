use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum PlayerId {
    Vlc,
    Mpv,
    MpcHc,
    MpcBe,
    Kmplayer,
    MpcQt,
}

impl PlayerId {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "vlc" => Some(Self::Vlc),
            "mpv" => Some(Self::Mpv),
            "mpc_hc" => Some(Self::MpcHc),
            "mpc_be" => Some(Self::MpcBe),
            "kmplayer" => Some(Self::Kmplayer),
            "mpc_qt" => Some(Self::MpcQt),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Vlc => "vlc",
            Self::Mpv => "mpv",
            Self::MpcHc => "mpc_hc",
            Self::MpcBe => "mpc_be",
            Self::Kmplayer => "kmplayer",
            Self::MpcQt => "mpc_qt",
        }
    }
}

pub(crate) struct PlayerSpec {
    pub(crate) id: PlayerId,
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) executables: &'static [&'static str],
}

// Keep the legacy ordering and names. mpv is an intentional addition.
pub(crate) static PLAYER_SPECS: &[PlayerSpec] = &[
    PlayerSpec {
        id: PlayerId::Vlc,
        name: "VLC",
        description: "VLC Media Player",
        executables: &["vlc.exe", "vlc"],
    },
    PlayerSpec {
        id: PlayerId::Mpv,
        name: "mpv",
        description: "mpv Media Player",
        executables: &["mpv.exe", "mpv"],
    },
    PlayerSpec {
        id: PlayerId::MpcHc,
        name: "MPC-HC",
        description: "Media Player Classic Home Cinema",
        executables: &["mpc-hc64.exe", "mpc-hc.exe", "mpc-hc"],
    },
    PlayerSpec {
        id: PlayerId::MpcBe,
        name: "MPC-BE",
        description: "Media Player Classic Black Edition",
        executables: &["mpc-be64.exe", "mpc-be.exe", "mpc-be"],
    },
    PlayerSpec {
        id: PlayerId::Kmplayer,
        name: "KMPlayer",
        description: "",
        executables: &["KMPlayer64.exe", "KMPlayer.exe", "kmplayer"],
    },
    PlayerSpec {
        id: PlayerId::MpcQt,
        name: "MPC-QT",
        description: "Media Player Classic Qute Theater",
        executables: &["mpc-qt64.exe", "mpc-qt.exe", "mpc-qt"],
    },
];

impl PlayerSpec {
    pub(crate) fn for_id(id: PlayerId) -> &'static Self {
        PLAYER_SPECS
            .iter()
            .find(|spec| spec.id == id)
            .expect("every player ID has a catalog entry")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Player {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) path: String,
}

impl Player {
    pub(crate) fn from_path(spec: &PlayerSpec, path: String) -> Self {
        Self {
            id: spec.id.as_str().to_owned(),
            name: spec.name.to_owned(),
            description: spec.description.to_owned(),
            path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PlayerWithDefault {
    #[serde(flatten)]
    pub(crate) player: Player,
    #[serde(rename = "isDefault")]
    pub(crate) is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AvailablePlayer {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PlayerDetails {
    pub(crate) success: bool,
    pub(crate) players: Vec<PlayerWithDefault>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SaveDefaultResult {
    pub(crate) success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) saved: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FolderOpenResult {
    pub(crate) success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

impl FolderOpenResult {
    pub(crate) fn opened(path: String) -> Self {
        Self {
            success: true,
            path: Some(path),
            error: None,
        }
    }

    pub(crate) fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            path: None,
            error: Some(error.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ProcessErrorEvent {
    pub(crate) name: &'static str,
    pub(crate) message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ExternalLaunchResult {
    pub(crate) success: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_ids_are_exact_and_reject_unknown_values() {
        for id in ["vlc", "mpv", "mpc_hc", "mpc_be", "kmplayer", "mpc_qt"] {
            assert_eq!(PlayerId::parse(id).map(PlayerId::as_str), Some(id));
        }
        for invalid in ["", "VLC", "mpc-hc", "mpc__be", "vlc\0", "../vlc"] {
            assert_eq!(PlayerId::parse(invalid), None);
        }
    }

    #[test]
    fn legacy_player_json_shapes_are_preserved() {
        let player = Player::from_path(
            PlayerSpec::for_id(PlayerId::Vlc),
            "C:\\Program Files\\VideoLAN\\VLC\\vlc.exe".to_owned(),
        );
        let base = serde_json::to_value(&player).unwrap();
        let keys = base
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            keys,
            ["description", "id", "name", "path"]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        );

        let detailed = serde_json::to_value(PlayerWithDefault {
            player,
            is_default: true,
        })
        .unwrap();
        assert_eq!(detailed["isDefault"], true);
        assert_eq!(detailed.as_object().unwrap().len(), 5);

        let details = serde_json::to_value(PlayerDetails {
            success: true,
            players: vec![],
        })
        .unwrap();
        assert_eq!(details, serde_json::json!({"success": true, "players": []}));
    }

    #[test]
    fn result_variants_do_not_add_null_fields() {
        assert_eq!(
            serde_json::to_value(FolderOpenResult::opened("C:\\Media".to_owned())).unwrap(),
            serde_json::json!({"success": true, "path": "C:\\Media"})
        );
        assert_eq!(
            serde_json::to_value(FolderOpenResult::failed("Путь не указан")).unwrap(),
            serde_json::json!({"success": false, "error": "Путь не указан"})
        );
        assert_eq!(
            serde_json::to_value(SaveDefaultResult {
                success: false,
                saved: None,
            })
            .unwrap(),
            serde_json::json!({"success": false})
        );
        assert_eq!(
            serde_json::to_value(SaveDefaultResult {
                success: true,
                saved: Some(false),
            })
            .unwrap(),
            serde_json::json!({"success": true, "saved": false})
        );
    }
}
