use crate::config::coach_config::{
    check_backend_readiness, update_backend_in_config_toml, BackendReadiness,
};
use crate::config::resolve_coach_home;
use anyhow::Result;

pub fn cmd_use(name: String) -> Result<()> {
    let coach_home = resolve_coach_home()?;
    let loaded = update_backend_in_config_toml(&coach_home, &name)?;

    let model = loaded.backend.model_name();
    if model.is_empty() {
        println!(
            "Switched active Coach Backend to `{}`",
            loaded.backend.backend_name()
        );
    } else {
        println!(
            "Switched active Coach Backend to `{}` (model: `{model}`)",
            loaded.backend.backend_name()
        );
    }

    if let BackendReadiness::MissingPrereq { message, hint } =
        check_backend_readiness(&coach_home, &loaded.backend)
    {
        eprintln!("Warning: {message}");
        eprintln!("Hint: {hint}");
    }

    Ok(())
}
