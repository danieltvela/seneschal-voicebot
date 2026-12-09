//! Agent-facing transactional settings tool (`seneschal_manage`).
//!
//! The model can prepare, inspect, apply (after external approval), list and
//! roll back changes. It cannot approve its own change: approval is performed
//! by `--approve-management` or the Control API.

use std::sync::Arc;

use async_trait::async_trait;

use seneschal_common::settings::{FieldError, SettingsPatch};
use seneschal_common::tools::Tool;
use seneschal_settings::ManagementService;
use seneschal_settings::management::{ApplyOutcome, ChangeRecord, PreparedChange};

pub struct ManagementTool {
    service: Arc<ManagementService>,
}

impl ManagementTool {
    pub fn new(service: Arc<ManagementService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl Tool for ManagementTool {
    fn name(&self) -> &str {
        "seneschal_manage"
    }

    fn description(&self) -> &str {
        "Prepara y aplica cambios de configuración permitidos con vista previa, aprobación \
         externa, auditoría y rollback. Acciones: prepare (patch), status (change_id), apply \
         (change_id, solo si ya fue aprobado), list y rollback (change_id). No puedes \
         aprobar tus propios cambios. Para cambios sensibles o con reinicio, prepara el \
         cambio y explica al usuario cómo aprobarlo en la superficie local."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["prepare", "status", "apply", "list", "rollback"],
                    "description": "prepare calcula el diff; status consulta; apply aplica un cambio aprobado; list muestra el historial reciente; rollback restaura la copia anterior."
                },
                "patch": {
                    "type": "object",
                    "description": "Parche de Settings para prepare. Solo claves del allowlist; las credenciales no se permiten."
                },
                "change_id": {
                    "type": "string",
                    "description": "Identificador devuelto por prepare."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let parsed: serde_json::Value = match serde_json::from_str(args) {
            Ok(value) => value,
            Err(error) => return format!("Argumentos inválidos: {error}"),
        };
        let action = parsed
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or("");

        match action {
            "prepare" => {
                let Some(patch) = parsed.get("patch") else {
                    return "Falta el objeto `patch` para prepare.".to_string();
                };
                let patch: SettingsPatch = match serde_json::from_value(patch.clone()) {
                    Ok(patch) => patch,
                    Err(error) => return format!("Parche inválido: {error}"),
                };
                match self.service.prepare(patch).await {
                    Ok(prepared) => render_prepared(&prepared),
                    Err(errors) => format!("Cambio rechazado: {}", render_errors(&errors)),
                }
            }
            "status" => {
                let Some(change_id) = required_id(&parsed) else {
                    return "Falta `change_id` para status.".to_string();
                };
                match self.service.get(change_id) {
                    Ok(Some(record)) => render_record(&record),
                    Ok(None) => format!("No existe el cambio '{change_id}'."),
                    Err(error) => error,
                }
            }
            "apply" => {
                let Some(change_id) = required_id(&parsed) else {
                    return "Falta `change_id` para apply.".to_string();
                };
                match self.service.apply(change_id).await {
                    Ok(outcome) => render_outcome(&outcome, "aplicado"),
                    Err(error) => format!("No se pudo aplicar: {error}"),
                }
            }
            "rollback" => {
                let Some(change_id) = required_id(&parsed) else {
                    return "Falta `change_id` para rollback.".to_string();
                };
                match self.service.rollback(change_id).await {
                    Ok(outcome) => render_outcome(&outcome, "revertido"),
                    Err(error) => format!("No se pudo revertir: {error}"),
                }
            }
            "list" => match self.service.list() {
                Ok(records) => render_list(&records),
                Err(error) => error,
            },
            "approve" => {
                "La aprobación no está disponible para el modelo. El usuario debe aprobar el \
                 cambio con `seneschal --approve-management <id>` o desde la superficie local \
                 de Control."
                    .to_string()
            }
            other => format!(
                "Acción desconocida '{other}'. Usa prepare, status, apply, list o rollback."
            ),
        }
    }
}

fn required_id(parsed: &serde_json::Value) -> Option<&str> {
    parsed
        .get("change_id")
        .and_then(|value| value.as_str())
        .filter(|id| !id.trim().is_empty())
}

fn render_prepared(prepared: &PreparedChange) -> String {
    let mut output = String::from("[CAMBIO PREPARADO — NO APLICADO]\n");
    output.push_str(&format!("ID: {}\n", prepared.id));
    output.push_str(&format!(
        "Tier: {}\n",
        match prepared.tier {
            seneschal_common::settings::SettingTier::Hot => "hot (sin reinicio)",
            seneschal_common::settings::SettingTier::Restart => "restart (requiere reinicio)",
        }
    ));
    output.push_str("Cambios:\n");
    for change in &prepared.changes {
        output.push_str(&format!(
            "- {}: {} -> {}\n",
            change.field, change.from, change.to
        ));
    }
    output.push_str(&format!(
        "\nAprobación requerida. Caduca en {} segundos.\n\
         Superficie local: `seneschal --approve-management {}` o \
         `POST /control/management/{}/approve`.\n\
         Después, usa action=apply con este change_id. No inventes la aprobación.",
        prepared.expires_in_secs, prepared.id, prepared.id
    ));
    if prepared.restart_required {
        output.push_str(
            "\nEste cambio es de tier restart: tras aplicarlo, el shell o el supervisor debe \
             reiniciar el sidecar.",
        );
    }
    output
}

fn render_outcome(outcome: &ApplyOutcome, verb: &str) -> String {
    let mut output = format!(
        "Cambio {} {}.\nTier: {}.\n",
        outcome.id,
        verb,
        match outcome.tier {
            seneschal_common::settings::SettingTier::Hot => "hot",
            seneschal_common::settings::SettingTier::Restart => "restart",
        }
    );
    if outcome.restart_required {
        output.push_str("Requiere reiniciar Seneschal para que el cambio tenga efecto completo.\n");
    } else {
        output.push_str("El cambio ya está activo.\n");
    }
    output
}

fn render_record(record: &ChangeRecord) -> String {
    let mut output = format!(
        "Cambio {}: tier={:?}, aprobado={}, aplicado={}, revertido={}.\n",
        record.id, record.tier, record.approved, record.applied, record.rolled_back
    );
    for change in &record.changes {
        output.push_str(&format!(
            "- {}: {} -> {}\n",
            change.field, change.from, change.to
        ));
    }
    output
}

fn render_list(records: &[ChangeRecord]) -> String {
    if records.is_empty() {
        return "No hay cambios de configuración registrados.".to_string();
    }
    let mut output = String::from("[CAMBIOS RECIENTES]\n");
    for record in records.iter().take(10) {
        output.push_str(&format!(
            "- {} tier={:?} aprobado={} aplicado={} revertido={} campos={}\n",
            record.id,
            record.tier,
            record.approved,
            record.applied,
            record.rolled_back,
            record
                .changes
                .iter()
                .map(|change| change.field.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ));
    }
    output
}

fn render_errors(errors: &[FieldError]) -> String {
    errors
        .iter()
        .map(|error| format!("{}: {}", error.field, error.message))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_prepare_explains_approval() {
        let prepared = PreparedChange {
            id: "chg_test".into(),
            tier: seneschal_common::settings::SettingTier::Restart,
            changes: vec![seneschal_settings::management::ChangeLine {
                field: "llm_model".into(),
                from: "old".into(),
                to: "new".into(),
            }],
            expires_in_secs: 900,
            restart_required: true,
        };
        let rendered = render_prepared(&prepared);
        assert!(rendered.contains("NO APLICADO"));
        assert!(rendered.contains("--approve-management chg_test"));
        assert!(rendered.contains("reiniciar"));
    }
}
