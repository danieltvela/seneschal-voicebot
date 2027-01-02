# Configuración

## Archivo activo

Los valores embebidos son neutros y solo usan proveedores compilados. El
escritorio muestra los ajustes habituales primero y agrupa los controles
experimentales o de bajo nivel (temperatura, presupuesto de memoria, rutas de
modelos, puertos,thinking y opciones de presentación) en **Advanced**.

El archivo efectivo se elige en este orden:

1. `SENECHAL_CONFIG_FILE`, si está definida.
2. `seneschal.pro.toml` o `seneschal.dev.toml` en el directorio de trabajo.
3. Configuración embebida en el binario.

`SENECHAL_ENV` selecciona `pro` o `dev`. Los archivos parciales se mezclan con
los valores embebidos, así que solo hace falta indicar lo que cambia.

El escritorio escribe el mismo archivo activo. Las escrituras son atómicas y
conservan comentarios y claves no relacionadas.

## Precedencia

Las variables de entorno ganan sobre el archivo. Si un valor tiene override de
entorno, Settings lo muestra como no editable para no simular un cambio que no
tendría efecto.

`SENESCHAL.md` y los archivos personales se resuelven primero en el directorio
de trabajo y después en el directorio del archivo de configuración.

## Cambios en caliente y cambios con reinicio

En caliente, sin reiniciar:

- Volumen de salida.
- Voz del TTS activo. La velocidad, cuando el backend la soporta (Kokoro,
  OpenAI, AVSpeech).
- Idioma.
- Palabra de activación.

Requieren reinicio:

- Endpoint o modelo del LLM.
- Presupuesto de memoria (`MEMORY_BUDGET_PCT`).
- Proveedor o endpoint de STT.
- Proveedor de TTS, checkpoint Phonon, catálogo de voces Phonon y rutas de
  modelos.
- `PHONON_LANGUAGE` (la normalización se fija al construir el modelo).
- Dispositivos de audio.
- Controles de dispositivo (`DEVICE_CONTROLS_ENABLED`,
  `DEVICE_CONTROLS_DEVICE_FILTER` y `device_controls_bindings`): los dos
  primeros aparecen en Settings; los bindings solo se editan en el TOML activo
  o con `DEVICE_CONTROLS_BINDINGS`. Requieren reinicio.
- Puertos de Control y WebSocket.
- Puerto y dirección del Tablero de presentación (`PRESENTATION_PORT`,
  `PRESENTATION_HOST`).
- Concierge, MCP y plugins.

Phonon no tiene multiplicador de velocidad; no se debe esperar que
`KOKORO_SPEED` u `OPENAI_TTS_SPEED` afecten a este backend.

En el escritorio, un cambio con reinicio hace que el shell detenga el sidecar,
lo arranque de nuevo y espere a la próxima conexión Control. El daemon no se
mata a sí mismo.

## Secretos

`LLM_API_KEY` puede escribirse desde Settings, pero nunca se devuelve en las
instantáneas. Una variable de entorno con el mismo nombre impide cambiarla
desde la aplicación, porque el entorno seguiría ganando.

Las instantáneas de capacidades muestran solo si una credencial está
configurada, nunca su valor.

`PRESENTATION_ACCESS_TOKEN` es el token del Tablero de presentación. Se
configura por entorno o TOML, requiere al menos 32 caracteres y no puede
cambiarse desde Settings ni desde `seneschal_manage`: para rotarlo, edita el
archivo o la variable y reinicia. El tablero solo muestra que la autenticación
está activada.

`CONTROL_ACCESS_TOKEN` y `WS_ACCESS_TOKEN` protegen respectivamente la Control
API y el WebSocket remoto. Se configuran por entorno o TOML, requieren al menos
32 caracteres y quedan fuera de Settings, `seneschal_manage`, los logs y las
instantáneas de capacidades; para rotarlos se edita el archivo o la variable y
se reinicia. `CONTROL_HOST`, `WS_HOST`, los límites WebSocket y los puertos
asociados sí aparecen en Settings con tier `restart`. `CONTROL_ALLOWED_HOSTS`,
`CONTROL_ALLOWED_ORIGINS`, `WS_ALLOWED_HOSTS` y `WS_ALLOWED_ORIGINS` son
listas separadas por comas solo de archivo/entorno.

## Cambios asistidos con aprobación

Seneschal puede preparar cambios de configuración desde la conversación:

1. `prepare` valida el parche y muestra un diff con los cambios y el tier.
2. El cambio queda pendiente durante 15 minutos. No se ha escrito nada.
3. El usuario lo aprueba en una superficie local:
   - `seneschal --approve-management <id>`, o
   - `POST /control/management/<id>/approve` desde el escritorio/Control.
4. `apply` aplica el cambio ya aprobado y guarda una copia del TOML anterior.
5. `rollback` restaura la copia y recarga la configuración en memoria.

El modelo no puede aprobar sus propios cambios y las credenciales quedan
fuera de este canal. Los cambios `restart` requieren reiniciar el sidecar
después de aplicarlos. El historial y los pendientes viven en el directorio
`management/` junto al archivo de configuración; la auditoría no guarda
secretos.

## Aplicación de cambios

Control expone:

- `GET /control/config`: valores efectivos, origen, tier y editabilidad.
- `POST /control/config/validate`: validación sin escribir.
- `POST /control/config/apply`: validación, escritura atómica y respuesta
  `hot` o `restart`.

Un parche inválido no escribe el archivo. Los errores son por campo.

## Prompt y archivos personales

`SENESCHAL.md` es el prompt base. El instalador y el asistente de escritorio
generan un prompt neutro en español o inglés según el idioma elegido y el
nombre opcional del usuario, sin personas de terceros ni nombres de autor. `USER_PROFILE.md`,
`INMUTABLE_RULES.md` y `MEMORIES.md` se inyectan en el prompt y se describen
en `memory-and-personalization`.

`set_prompt_build` no persiste cambios en `SENESCHAL.md`: solo mantiene estado
en memoria mientras se construye un prompt. La edición persistente se hace en
el archivo o, en el futuro, mediante el sistema de autogestión.
