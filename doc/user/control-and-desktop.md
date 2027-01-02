# Control API y escritorio

## Control API

Con la feature `control`, Seneschal expone HTTP y SSE en `CONTROL_PORT`.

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

`CONTROL_HOST` decide la interfaz de escucha. El valor por defecto es
`0.0.0.0` para companions y uso headless. El escritorio empaquetado fija
`127.0.0.1`.

La API no tiene autenticación. No la expongas a una red no confiable.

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

Los cambios con tier `restart` hacen que el shell reinicie el sidecar y espere
la próxima conexión. Los cambios `hot` se aplican sin reiniciar.

## Primer arranque

El onboarding resuelve el archivo de configuración, crea un TOML mínimo si no
existe, guía la elección de LLM, backends, modelos y audio, y exige una
confirmación audible antes de marcar la instalación como completada.

El marcador del onboarding vive en el directorio de configuración de la app y
nunca guarda secretos.

## Companion remoto

Con la feature `remote`, `WS_PORT` abre el servidor WebSocket para audio
remoto. Requiere `control` para los eventos compartidos. Consulta
`doc/IOS_COMPANION.md` para el protocolo y las limitaciones de red.

La app companion de iOS y watchOS se muestra con el nombre **Seneschal**. Sus
identificadores de bundle, targets, nombres de permisos y metadatos usan el
espacio de nombres `seneschal` (`org.veladan.seneschal-ios-companion*`).
