# Skills nativas

Una skill es un documento de procedimiento que Seneschal carga solo cuando la
tarea lo necesita. No se inyecta completo en cada turno: primero aparece un
índice breve y después se lee la skill relevante.

## Formato

Cada skill es un directorio con un `SKILL.md`:

```markdown
---
name: pdf-tools
description: Extrae texto y tablas de archivos PDF. Úsala para leer o inspeccionar PDFs.
---

# Herramientas PDF

Lee `references/formats.md` antes de convertir un documento.
```

Reglas:

- `name` usa minúsculas, números y guiones; máximo 64 caracteres.
- `description` es obligatoria, máximo 1024 caracteres.
- El cuerpo no puede superar 24 000 caracteres.
- Los archivos auxiliares viven bajo `references/`, `templates/`, `scripts/`,
  `assets/` o `examples/`.
- Los scripts no se ejecutan automáticamente. Una skill es instrucciones, no
  un plugin.

## Dónde se guardan

`SENESCHAL_SKILLS_DIR` define la raíz. Si no está definida, se usa el
directorio de datos de la aplicación:

- Linux: `~/.local/share/seneschal/skills`
- macOS: `~/Library/Application Support/Seneschal/skills`

Cada skill ocupa un subdirectorio. El directorio `.management/` guarda cambios
pendientes, auditoría y estado; no se muestra como skill.

## Uso

El concierge recibe `skill_list`, `skill_view` y `skill_manage`.

- `skill_list` devuelve el índice: nombre y descripción.
- `skill_view` carga una skill o uno de sus archivos de referencia.
- `skill_manage` prepara, aplica o revierte cambios.

Puedes pedirlo en lenguaje natural:

- «¿Qué skills tienes?»
- «Crea una skill para preparar mis reuniones semanales.»
- «Lee la skill pdf-tools y úsala con este documento.»
- «Borra la skill reunion-semanal.»

## Aprobación de cambios

El modelo no puede aprobar sus propios cambios:

1. `skill_manage create/update/delete/write_file` prepara un cambio pendiente
   con un `change_id`.
2. El usuario lo aprueba en la superficie local:
   `seneschal --approve-skill <id>`.
3. El modelo llama a `skill_manage apply` con ese `change_id`.
4. `rollback` restaura la versión anterior.

Los cambios caducan a los 15 minutos. El historial se guarda en
`.management/audit.jsonl` y no contiene credenciales.

## Seguridad

- Una skill puede contener instrucciones para el modelo; trátala como código
  de confianza.
- No ejecutes scripts de skills automáticamente. Si una skill necesita una
  acción, debe indicar qué herramienta o especialista usar.
- Las skills no modifican el prompt base, los permisos ni las políticas de
  autogestión.
- No guardes secretos en una skill.
