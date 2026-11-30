
pub(crate) const DEPTH_BEFORE_SHADER: u32 = 1 << 12;
const DEPTH_STENCIL_EXPORT: u32 = 0b111;
const PRE_SHADER_DEPTH_COVERAGE: u32 = 1 << 23;

fn off() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| std::env::var("BLACKBEBE_EARLY_DEPTH").as_deref() == Ok("0"))
}

pub(crate) fn early_depth(db_shader_control: u32) -> Result<bool, String> {
    if db_shader_control & DEPTH_BEFORE_SHADER == 0 || off() {
        return Ok(false);
    }
    if db_shader_control & DEPTH_STENCIL_EXPORT != 0 {
        return Err(format!("DB_SHADER_CONTROL {db_shader_control:#x}: depth before the shader with a depth / stencil export (D3D ignores the export; the console's behaviour is not measured)"));
    }
    if db_shader_control & PRE_SHADER_DEPTH_COVERAGE != 0 {
        return Err(format!("DB_SHADER_CONTROL {db_shader_control:#x}: PRE_SHADER_DEPTH_COVERAGE (bit 23) is not measured"));
    }
    Ok(true)
}

