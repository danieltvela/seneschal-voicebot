# 49 — Controles de dispositivo de audio (HID / AVRCP / evdev)

**Estado:** Fases 1 y 2 implementadas. Fases 3 y 4 documentadas como
trabajo futuro; **no están disponibles** todavía y no se anuncian en
`seneschal_help` ni en la guía de usuario como capacidades actuales.

## Motivación

Los headsets y speakerphones suelen exponer botones estándar de control
(silenciar micrófono, reproducir/pausar, siguiente/anterior, avance/retroceso,
volumen). En macOS CoreAudio/IOHID permitía usar algunos de esos controles; en
Linux el sistema operativo ya los traduce a eventos estándar por dos vías:

1. **HID → evdev**: el kernel (`hid-generic`, `hid-plantronics`, …) convierte
   usages HID estándar y las usages propietarias que conoce en códigos Linux
   (`KEY_MICMUTE`, `KEY_PLAYPAUSE`, `KEY_NEXTSONG`, `KEY_PREVIOUSSONG`,
   `KEY_FASTFORWARD`, `KEY_REWIND`, `KEY_VOLUMEUP`, …). El Poly BT700, por
   ejemplo, anuncia en `evdev` `mic_mute`, `play_pause`, `play`, `pause`,
   `next`, `previous`, `volume_up` y `volume_down`.
2. **Bluetooth AVRCP**: BlueZ crea un dispositivo de entrada virtual
   `<dispositivo> (AVRCP)` que también aparece en `evdev` con las mismas
   teclas. Requiere un adaptador Bluetooth operativo y soporte `uinput`.

Esto permite que Seneschal observe botones estándar **sin código específico
por modelo** y sin interpretar descriptores HID propietarios.

Otros medios contemplados en el diseño:

- **ALSA/UAC y PipeWire/PulseAudio**: controles absolutos de mute/volumen y
  enrutado (fase 3).
- **BlueZ D-Bus**: presencia/conexión de headsets nativos y perfiles (fase 3).
- **`EV_SW`**: eventos de inserción de jack analógico (`SW_HEADPHONE_INSERT`,
  `SW_MICROPHONE_INSERT`, …), ya clasificados por el monitor como base para
  integraciones futuras.
- **MPRIS**: salida opcional para reenviar transporte a reproductores (fase 3).
- **LE Audio (MCP/MCS, MICP/MICS, VCP)** y **HFP/HSP**: estándares correctos
  para botones/mute de llamadas y micrófono, pero el soporte Linux de
  usuarios todavía es desigual; quedan como adaptadores de fase 4.

## Fase 1 y 2 (implementado)

### Flujo

```text
HID / BlueZ AVRCP
  → kernel evdev (/dev/input/eventN)
  → seneschal_extras::device_controls (monitor read-only, Linux)
  → DeviceControlEvent (Button / Switch / DeviceAdded / DeviceRemoved / MonitorReady / MonitorError)
  → binding cerrado de Seneschal (DeviceControlBindings)
  → acción: mute de entrada, mute TTS, interrupción, modo, notificación al agente
```

- `crates/seneschal-common/src/device_controls.rs`: modelo semántico
  `DeviceButton`, `DeviceControlAction`, `DeviceControlBindings`; parser y
  validación estricta.
- `crates/seneschal-extras/src/device_controls/`: monitor Linux:
  - escaneo de `/dev/input/event*` cada 1 s para hotplug;
  - lectura **no exclusiva** (`O_NONBLOCK`, sin `EVIOCGRAB`): no quita las
    teclas al escritorio;
  - filtro por lista blanca de códigos estándar; ignora releases y autorepeat;
  - debounce por botón/dispositivo de 150 ms;
  - por defecto solo abre dispositivos relacionados con audio: HID de un
    dispositivo USB con interfaz Audio Class (`01`), HID Bluetooth
    (`HID_ID=0005:`/`BUS=0005`), o input virtual `(AVRCP)`;
  - `DEVICE_CONTROLS_DEVICE_FILTER` (subcadenas separadas por comas sobre
    nombre/phys/vendor:product) permite sustituir la autodetección;
  - nunca abre dispositivos de teclado no relacionados ni registra códigos de
    texto.
- `src/main.rs`: canal `mpsc<DeviceControlEvent>` consumido en el `select!` del
  bucle de audio. Las pulsaciones se ejecutan con acciones cerradas; nunca se
  envían eventos crudos al LLM.
- `--list-device-controls` / `list-device-controls`: diagnóstico de solo
  lectura que lista dispositivos con botones estándar, elegibilidad, botones y
  filtro activo.
- `seneschal_help` (`action=capabilities`) muestra si los controles están
  habilitados, si el monitor está activo, los dispositivos detectados, los
  bindings efectivos y el último aviso de permisos.
- `seneschal_doctor` añade un chequeo `device_controls` con pista accionable.

### Acciones disponibles

`DeviceControlAction` es un enum cerrado; no hay shell, rutas ni plantillas
arbitrarias:

| Valor de configuración | Efecto |
|---|---|
| `none` | Sin acción (también es el valor por defecto si falta la clave). |
| `toggle_input_mute` | Alterna el silenciado de la entrada de Seneschal. Mientras está activo, el bucle de audio drena los chunks sin alimentar VAD/STT/EOT/captura de sesión. No controla el LED del dispositivo ni el mute físico del firmware. |
| `toggle_tts_mute` | Alterna el mute de salida TTS, igual que la TUI o `POST /control/mute`; emite `MuteChanged` en Control si está compilado. |
| `interrupt` | Envía `VoiceInput::BargeIn`: cancela el turno activo y las anuncios pendientes. |
| `set_mode_active` | Fija el modo de conversación en `Active`. |
| `set_mode_ambient` | Fija el modo de conversación en `AmbientLocked`. |
| `toggle_mode` | Alterna entre `Active` y `Ambient` (ambiente automático). |
| `notify_agent` | Envía una `SystemNotification` acotada al agente para que responda/hable; usa un mensaje localizado integrado. |
| `notify_agent: <texto>` | Igual que `notify_agent`, con un detalle personalizado de hasta 200 caracteres, sin caracteres de control. |

Una pulsación física HID/AVRCP es un **toggle**, no un estado absoluto
`mute on` / `mute off`; el estado de mute es el que mantiene Seneschal. Los
LED/sensores de mute propietarios no se sincronizan.

### Configuración

Los campos se definen en `seneschal.pro.toml` y `Config` (serde), se pueden
sobrescribir por entorno y requieren reinicio (tier `restart`):

| Clave TOML | Env | Tipo / default | Validación | Origen, tier, secreto, riesgo y persistencia |
|---|---|---|---|---|
| `device_controls_enabled` | `DEVICE_CONTROLS_ENABLED` | bool, `true` | `1`/`true` vs `0`/`false` | TOML/env; restart; no secreto; riesgo bajo (habilita lectura de evdev filtrada). Aparece en Settings como `audio.device_controls_enabled`; escritura atómica con rollback del servicio de Settings. |
| `device_controls_device_filter` | `DEVICE_CONTROLS_DEVICE_FILTER` | string, vacío | ≤512 caracteres, sin caracteres de control; entradas separadas por comas | TOML/env; restart; no secreto; riesgo bajo (amplía dispositivos observados). Aparece en Settings como `audio.device_controls_device_filter`; rollback por Settings. |
| `device_controls_bindings` | `DEVICE_CONTROLS_BINDINGS` | tabla, `{}` | Claves = botones de la tabla siguiente; valores = acciones cerradas; `notify_agent` ≤200 caracteres, sin controles; claves desconocidas rechazadas | Solo TOML/env (no editable desde Settings ni `seneschal_manage` en esta fase); restart; no secreto; riesgo bajo (solo acciones acotadas). Persistencia: edición del TOML activo o variable de entorno. Para rollback, revertir el TOML o quitar la variable y reiniciar. |

`DEVICE_CONTROLS_BINDINGS` usa `;` como separador de entradas para que los
mensajes de `notify_agent: ...` puedan contener comas y dos puntos:

```dotenv
DEVICE_CONTROLS_BINDINGS="mic_mute=toggle_input_mute; play_pause=interrupt; next=notify_agent: El usuario quiere siguiente pista"
```

Botones válidos: `mic_mute`, `mute`, `volume_up`, `volume_down`, `play_pause`,
`play`, `pause`, `stop`, `next`, `previous`, `fast_forward`, `rewind`.

Ejemplo TOML:

```toml
device_controls_enabled = true
device_controls_device_filter = ""

[device_controls_bindings]
mic_mute = "toggle_input_mute"
play_pause = "interrupt"
next = "notify_agent: El usuario ha pedido avanzar"
```

### Permisos

Leer `/dev/input/event*` requiere acceso del usuario. Opciones documentadas:

- regla udev con `TAG+="uaccess"` (archivo de ejemplo en
  `packaging/udev/99-seneschal-device-controls.rules`), o
- pertenecer al grupo `input` (funciona también sin sesión gráfica; concede
  acceso a todos los dispositivos de entrada).

Sin permiso, el monitor no falla el arranque: registra un aviso una vez, lo
expone en `seneschal_help` y `seneschal_doctor`, y `--list-device-controls`
sigue funcionando porque solo lee sysfs.

### Límites conocidos de las fases 1–2

- Solo Linux (evdev). En macOS/otras plataformas el monitor marca la capacidad
  como no soportada.
- Solo botones que el kernel exponga como códigos Linux estándar. Un HID
  propietario sin mapeo del kernel (`hid-generic`/driver específico) no produce
  eventos; el arreglo sería un quirk del kernel, no código por modelo en
  Seneschal.
- `#` y estados absolutos de mute/LED no se garantizan por HID genérico.
- HFP/HSP y LE Audio MCP/MICS no están cubiertos aún.
- No se graban los eventos: el escritorio sigue recibiendo las mismas teclas
  (volumen, play/pause del reproductor, etc.). Para consumir un botón en
  exclusiva haría falta `EVIOCGRAB` con reinyección y no se recomienda en v1.

## Fase 3 (parcial)

Implementado en la iteración actual:

- Detección de conexión/reconexión de audio en `device_monitor` (Linux):
  tarjetas/nodos de PipeWire/PulseAudio (`pactl`), `bluetoothctl` como
  alternativa, `wireless_status` del kernel y una sonda HID aislada y opcional
  para dongles Poly BT600/BT700 que no exponen estado estándar. Cada conexión
  nueva envía el saludo de sistema configurado; el baseline de arranque no
  duplica el saludo inicial.
- Indicador `MIC MUTE ON` (rojo) / `MIC MUTE OFF` (gris) en la barra de estado
  de la TUI, inicialmente `OFF` y actualizado desde el flag compartido
  `input_muted`.

Pendiente de la fase 3:

- Adaptador PipeWire/ALSA mixer para leer y escribir mute/volumen de
  captura/salida (`Capture Switch`, `PCM Playback Switch`, etc.) y sincronizar
  el estado real cuando el dispositivo lo soporte.
- Escucha event-driven de cambios de ruta y re-enrutado de streams (la
  presencia actual es por sondeo).
- Salida MPRIS opcional: `play_pause`, `next`, `previous`, `fast_forward`,
  `rewind` pueden reenviarse al reproductor activo (`org.mpris.MediaPlayer2.Player`).
- Acciones nuevas evaluadas: controlar el mute/volumen del dispositivo o del
  sistema (no solo el gate interno de Seneschal), y binding opcional por
  dispositivo/perfil.

## Fase 4 (planificada, no implementada)

Objetivo: controles Bluetooth modernos más allá de HID/AVRCP.

- LE Audio: adaptadores para Media Control Profile/Service (MCP/MCS) y
  Microphone Control Profile/Service (MICP/MICS) con notificaciones de mute
  absoluto, y Volume Control Profile (VCP). Depende de que BlueZ/PipeWire
  expongan estos servicios de forma estable en la distribución objetivo
  (BlueZ 5.82 incluye MICP experimental; PipeWire 1.4 soporta BAP/VCP pero la
  exposición genérica a apps de MCS/MICS todavía no es uniforme).
- HFP/HSP: eventos de botones de llamada/mute mediante pila de telefonía
  (oFono/ModemManager/PipeWire telephony), solo si se decide soportar ese
  perfil; no hay una API D-Bus genérica y estable hoy.
- Abstracción `ControlSource` adicional para incorporar estas fuentes sin
  cambiar el modelo de eventos ni los bindings cerrados.

## Tests y QA de esta fase

- `seneschal-common`: parser/validación de acciones, bindings TOML/env, claves
  desconocidas, mensajes acotados.
- `seneschal-extras`: bitmap de capacidades (`Poly BT700` como fixture),
  clasificación de códigos `EV_KEY`/`EV_SW`, debounce, reglas de elegibilidad
  automática/filtro, snapshot sin rutas ni secretos.
- `seneschal-extras` / `seneschal-settings`: config, Settings y snapshot de
  `seneschal_help`/`seneschal_doctor`.
- `make qa` (fmt, clippy, tests default/full, e2e, build).
