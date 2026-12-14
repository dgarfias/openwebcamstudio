use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "open-webcam-studio-ctl",
    about = "Control the Open Webcam Studio daemon",
    long_about = "Control the Open Webcam Studio daemon over D-Bus.\n\n\
        Effects have friendly subcommands (portrait-blur, background). Run one\n\
        with no flags to print its current state, or pass flags to change\n\
        settings. `set` is a low-level escape hatch.",
    version = shared::version::VERSION
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Show daemon status and capabilities.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Print only the one-word status (Waybar-friendly).
        #[arg(long)]
        short: bool,
    },
    /// Inspect system environment, models, NPU, cameras, and daemon health.
    Doctor {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Arm the virtual camera (camera opens on demand when a consumer connects).
    Start,
    /// Tear down the pipeline and release the camera.
    Stop,
    /// View or switch inference execution provider (auto, cpu, npu).
    Inference {
        /// Target provider (auto, cpu, npu). If omitted, displays current provider info.
        provider: Option<String>,
        /// Forget recorded NPU failures and reload the models.
        #[arg(long, conflicts_with = "provider")]
        retry: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// List every effect with its current enabled state.
    Effects,

    /// Enable an effect.
    Enable {
        #[arg(value_enum)]
        effect: EffectArg,
    },
    /// Disable an effect.
    Disable {
        #[arg(value_enum)]
        effect: EffectArg,
    },
    /// Flip an effect on/off.
    Toggle {
        #[arg(value_enum)]
        effect: EffectArg,
    },

    /// Portrait Blur: blur the background behind you.
    PortraitBlur {
        #[command(flatten)]
        toggle: EnableFlags,
        /// Blur strength (0-100).
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
        strength: Option<u8>,
    },

    /// Background replace: swap the background for a color or image.
    Background {
        /// `none` to clear/disable, a `#RRGGBB` color, or a path to an image.
        /// Omit to print the current background.
        value: Option<String>,
        /// Disable the effect without changing the stored background.
        #[arg(long)]
        off: bool,
    },

    Passthrough {
        /// Bypass all effects — raw camera passthrough.
        #[arg(long)]
        on: bool,
        /// Re-enable effects (turn passthrough off).
        #[arg(long, conflicts_with = "on")]
        off: bool,
    },

    /// Low-level: set any effect param directly (EFFECT.KEY VALUE).
    Set {
        /// e.g. portrait_blur.strength
        assignment: String,
        value: String,
    },

    /// Camera selection and virtual-camera info.
    Camera {
        #[command(subcommand)]
        command: CameraCommand,
    },

    /// Manage starting the daemon automatically with the desktop session.
    Autostart {
        #[command(subcommand)]
        command: AutostartCommand,
    },

    /// Stream EffectChanged signals until interrupted.
    Watch,
}

/// Shared --on / --off pair for effect subcommands.
#[derive(Debug, clap::Args)]
pub(crate) struct EnableFlags {
    /// Enable the effect.
    #[arg(long)]
    pub(crate) on: bool,
    /// Disable the effect.
    #[arg(long, conflicts_with = "on")]
    pub(crate) off: bool,
}

impl EnableFlags {
    pub(crate) fn resolve(&self) -> Option<bool> {
        if self.on {
            Some(true)
        } else if self.off {
            Some(false)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum EffectArg {
    PortraitBlur,
    BgReplace,
}

impl EffectArg {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::PortraitBlur => "portrait_blur",
            Self::BgReplace => "bg_replace",
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum CameraCommand {
    /// List available cameras (the active one is marked).
    List,
    /// Select a camera by id or /dev/videoN path.
    Select { id: String },
    /// Show the virtual-camera node info.
    Info,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AutostartCommand {
    /// Start the daemon automatically with the graphical session.
    Enable,
    /// Stop starting the daemon automatically.
    Disable,
    /// Show whether autostart is enabled and the daemon is running.
    Status,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;
    use shared::dbus::EFFECT_IDS;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("open-webcam-studio-ctl").chain(args.iter().copied()))
    }

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn effect_args_cover_every_daemon_effect() {
        let ids: Vec<_> = EffectArg::value_variants().iter().map(|e| e.id()).collect();
        assert_eq!(ids, EFFECT_IDS);
    }

    #[test]
    fn enable_flags_resolve() {
        let flags = |on, off| EnableFlags { on, off }.resolve();
        assert_eq!(flags(true, false), Some(true));
        assert_eq!(flags(false, true), Some(false));
        assert_eq!(flags(false, false), None);
    }

    #[test]
    fn on_and_off_conflict() {
        assert!(parse(&["portrait-blur", "--on", "--off"]).is_err());
        assert!(parse(&["passthrough", "--on", "--off"]).is_err());
    }

    #[test]
    fn numeric_flags_are_range_checked() {
        assert!(parse(&["portrait-blur", "--strength", "100"]).is_ok());
        assert!(parse(&["portrait-blur", "--strength", "101"]).is_err());
    }

    #[test]
    fn kebab_case_values_parse_to_enums() {
        let cli = parse(&["enable", "bg-replace"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Enable {
                effect: EffectArg::BgReplace
            }
        ));
        assert!(parse(&["enable", "not-an-effect"]).is_err());
    }
}
