# Control API y escritorio

## Control API

Con la feature `control`, Seneschal expone HTTP y SSE en `CONTROL_PORT`.
Todas las rutas exigen autenticación con token, incluidas `state`, `events`,
`history`, `sessions`, `input`, `permission`, `config`, `management`, `models`,
`nemo`, `audio` y `health`.

Endpoints principales:

- `GET /control/state`: estado del pipeline.
- `GET /control/events`: flujo SSE de eventos.
- `GET /control/history`: historial de conversación.
- `GET /control/health`: comprobación de salud.
- `POST /control/input`: inyectar texto como entrada.
- `POST /control/mute`: silenciar o reactivar TTS.
- `POST /control/barge_in`: interrumpir la reproducción.
- `GET /control/config`, `/validate`, `/apply`: Settings.
- `GET /control/onboarding/defaults`: recomendación por plataforma y presets
  disponibles (`mac-local`, `linux-local`, `linux-nemo`, `byo-endpoint`).
- `POST /control/onboarding/test-llm`: prueba real de conexión y llamada de
  herramienta para el preset BYO; devuelve comprobaciones con pistas guiadas.
- `GET /control/models` y acciones de descarga/activación.
- `GET /control/audio/*`: dispositivos, pruebas y diagnóstico.
- `GET /control/pairing`: código de emparejamiento y URI para QR (requiere token).
- `POST /control/pair`: canjea un código de emparejamiento de un solo uso por un
  token de sesión temporal (sin token previo; limitado por tasa).
- `GET /control/memory`: perfil, reglas y recuerdos con origen y confianza, más
  las acciones auditadas.
- `GET /control/actions` y `POST /control/actions/{id}/revert`: auditoría de
  acciones externas y reversión de cambios de memoria aplicados.
- `GET /control/approvals`, `POST /control/approvals/{id}/approve` y
  `POST /control/approvals/{id}/deny`: aprobaciones pendientes de la política
  de acciones (memoria, calendario/recordatorios, comunicación externa,
  destructivas).
- `GET /control/tasks`: tareas del registro durable de delegaciones (issue #8)
  con sus aprobaciones pendientes asociadas; no hay un segundo rastreador.

### Seguridad y exposición

- `CONTROL_HOST` decide la interfaz de escucha. El valor por defecto es
  `127.0.0.1` (solo loopback). Para companions en LAN hay que fijar
  explícitamente `CONTROL_HOST=0.0.0.0` (o la IP concreta).
- `CONTROL_ACCESS_TOKEN` (o `control_access_token`) es obligatorio cuando
  `CONTROL_PORT` está activo: al menos 32 caracteres, sin espacios al borde ni
  caracteres de control. Es un secreto: no aparece en Settings, logs,
  `seneschal_help` ni instantáneas de capacidades.
- El cliente envía el token en `Authorization: Bearer <token>` (también se
  aceptan cabeceras dedicadas como `X-Seneschal-Token`). **Nunca** se acepta un
  token en la query string; esas peticiones se rechazan con 401.
- Las peticiones con `Host` u `Origin` no permitidos se rechazan con 403. Los
  orígenes loopback (`localhost`, `127.0.0.1`, `[::1]`) están permitidos;
  `CONTROL_ALLOWED_HOSTS` y `CONTROL_ALLOWED_ORIGINS` añaden valores explícitos
  (separados por comas). Las peticiones `Sec-Fetch-Site: cross-site` se
  rechazan.
- Los fallos de autenticación se limitan a 10 por minuto y las peticiones a 120
  por minuto; al superar el límite se responde 429 con `Retry-After`. Los
  cuerpos HTTP se limitan a 1 MiB.
- El emparejamiento para móviles usa un código de un solo uso (10 minutos) y
  una URI `seneschal://pair?host=...&port=...&code=...` apta para generar un QR.
  El canje devuelve un token de sesión temporal (24 h) y rota el código. La URI
  nunca contiene el token de acceso permanente.
- Para acceso WAN, no publiques el puerto en claro: usa un túnel privado HTTPS
  (por ejemplo Tailscale Serve) o reenvío SSH. El daemon habla HTTP plano en su
  listener local.

### Emparejamiento móvil

1. Arranca Seneschal con `CONTROL_PORT=9001`, `CONTROL_HOST=127.0.0.1` (o la IP
   de LAN) y `CONTROL_ACCESS_TOKEN` (32+ caracteres).
2. Desde una superficie ya autenticada (escritorio o CLI) consulta
   `GET /control/pairing` para obtener el código y la URI del QR.
3. La app móvil escanea el QR y llama a `POST /control/pair` con
   `{"code":"..."}` sin token. Recibe un token de sesión temporal que usa como
   `Authorization: Bearer` en REST/SSE.
4. El código caduca a los 10 minutos y se invalida tras el primer canje.

Si el companion antiguo usaba `CONTROL_HOST=0.0.0.0` sin token, debe migrarse:
configura el token, empareja el dispositivo y no expongas el puerto en claro
fuera de la LAN o de un túnel privado.

## Tablero de presentación

El Tablero de presentación (issue #47) usa un puerto propio,
`PRESENTATION_PORT`, bajo la misma feature `control`. Expone solo
`/presentation/*` con autenticación por token (`PRESENTATION_ACCESS_TOKEN`) y
nunca monta las rutas `/control/*`. Por defecto escucha en `127.0.0.1`; para
verlo desde un iPad u otra máquina usa `PRESENTATION_HOST=0.0.0.0` en una LAN
de confianza o un túnel privado HTTPS. Consulta el tema
`presentation-board` de esta guía.

## Escritorio

La app Tauri arranca el binario como sidecar y consume Control REST/SSE.
Incluye:

- Settings por categorías, con origen y tier; los controles experimentales se
  agrupan en **Advanced**.
- Onboarding de primera ejecución con presets que solo usan proveedores
  compilados: Mac local, Linux local, Linux NeMo (servicios verificados) y BYO
  endpoint (conexión + tool-call probados); escribe un `SENESCHAL.md` neutro
  según idioma y nombre opcional.
- Diagnóstico de solo lectura (`seneschal --doctor`) con correcciones guiadas.
- Diagnóstico de audio (permisos, loopback, pruebas).
- Gestor de modelos y servicios NeMo, incluidos los dos checkpoints Phonon y su
  paquete compartido de voces. Un checkpoint o catálogo nuevo requiere reinicio.
- Reinicio coordinado del sidecar.
- Vista **Review**: perfil, reglas y recuerdos con su origen y confianza,
  historial de acciones con botón para revertir cambios de memoria, y
  aprobaciones pendientes/tareas con botones para aprobar o denegar.

Los cambios con tier `restart` hacen que el shell reinicie el sidecar y espere
la próxima conexión. Los cambios `hot` se aplican sin reiniciar.

## Primer arranque

El onboarding resuelve el archivo de configuración, crea un TOML mínimo si no
existe, guía la elección de LLM, backends, modelos y audio, y exige una
confirmación audible antes de marcar la instalación como completada.

El marcador del onboarding vive en el directorio de configuración de la app y
nunca guarda secretos.

## Companion remoto

Con la feature `remote`, `WS_PORT` abre el servidor WebSocket `/ws` para audio
remoto. Requiere token obligatorio (`WS_ACCESS_TOKEN`) y escucha por defecto en
`127.0.0.1` (`WS_HOST`). El cliente puede autenticarse en la cabecera
`Authorization: Bearer <token>` o enviando un primer mensaje
`{"type":"auth","token":"..."}` antes de `session.start`; la autenticación tiene
un timeout (`WS_PREAUTH_TIMEOUT_SECS`, 5 s por defecto). Los tokens en query
string se rechazan. Se rechazan `Origin`/`Host` ajenos, el audio antes de
autenticar y los frames/mensajes mayores que los límites configurados
(`WS_MAX_FRAME_BYTES` y `WS_MAX_MESSAGE_BYTES`, 64 KiB por defecto). Solo hay un
cliente de audio a la vez: el segundo recibe HTTP 409. Consulta
`doc/IOS_COMPANION.md` para el protocolo y las limitaciones de red.

La app companion de iOS y watchOS se muestra con el nombre **Seneschal**. Sus
identificadores de bundle, targets, nombres de permisos y metadatos usan el
espacio de nombres `seneschal` (`org.veladan.seneschal-ios-companion*`).
