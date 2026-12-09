pub mod hello;
pub mod httpflv;
pub mod observability;
pub mod whep;
pub mod whip;

pub mod params {
    pub const AUDIO_ONLY_KEY: &str = "audioOnly";
    pub const VIDEO_ONLY_KEY: &str = "videoOnly";
    pub const BACKTRACK_GOP_KEY: &str = "backtraceGopCnt";
    pub const MOD_EX_KEY: &str = "modex";
    pub const LEGACY_KEY: &str = "legacy";
}
