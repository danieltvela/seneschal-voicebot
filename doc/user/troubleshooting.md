# Diagnóstico

Seneschal puede ejecutar un diagnóstico de solo lectura. Pídelo en lenguaje
natural («hazme un diagnóstico», «¿por qué no funciona el TTS?»), usa
`seneschal_doctor` directamente o ejecuta `seneschal --doctor` desde la
terminal (`--doctor-no-probe` omite las pruebas HTTP). Comprueba el archivo de
configuración, overrides de entorno, endpoints, modelos, audio, especialistas
y MCP. El informe incluye **correcciones guiadas** con la acción concreta para
cada aviso o error. Nunca modifica ajustes ni muestra credenciales.

Con `probe_endpoints=false` se omite la comprobación HTTP. La acción `config`
de `seneschal_help` muestra los ajustes permitidos, su origen y si están
bloqueados por entorno.

## «Another Seneschal instance is already running»

Seneschal es de instancia única: necesita el micrófono, los puertos de Control
(9001 por defecto) y WebSocket, y su propio log. Si al arrancar aparece ese
error, ya hay un proceso `seneschal` vivo (a veces en otra pestaña o terminal).
Ciérralo con `Ctrl+C` y vuelve a lanzar. Si no encuentras la ventana, localízalo
con `pgrep -a seneschal` y termínalo. Dos instancias a la vez dejan la segunda
sin audio y sin Control, y su TUI parece congelada: estado fijo en `IDLE` y sin
mensajes nuevos.

## El endpoint BYO no pasa la prueba

- Verifica la URL base (con o sin `/v1`) y la API key; la prueba usa
  `GET /v1/models` y `POST /v1/chat/completions`.
- El modelo debe existir en la lista del servidor y devolver una llamada de
  herramienta (`tool_calls`) compatible con OpenAI; un modelo sin function
  calling falla con una pista guiada.
- Si el endpoint no responde, revisa la red o el servicio y vuelve a probar
  desde el onboarding.

## El preset Linux NeMo no continúa

El preset exige que Nemotron ASR y el TTS compatible con OpenAI respondan en
`/v1/models`; no asume que `localhost:8025` esté arrancado. Levanta los
servicios NeMo o usa el preset Linux local. `seneschal --doctor` muestra qué
endpoint falla y la corrección recomendada.

## Seneschal no responde

1. Comprueba que el pipeline está en modo activo o que has dicho la palabra de
   activación.
2. Revisa el estado del LLM en `LLM_URL`.
3. Revisa el estado del STT en `STT_URL`.
4. Comprueba los logs de `seneschal`, `stt`, `llm` y `tts`.
5. Pide el estado de capacidades a `seneschal_help` para ver qué proveedores y
   herramientas están activos.

## No hay audio de salida

- Comprueba `AUDIO_OUTPUT_VOLUME` y que TTS no esté silenciado.
- Verifica el dispositivo con `--list-devices`.
- Prueba el altavoz desde el escritorio.
- En OpenAI TTS, revisa URL, voz y frecuencia de muestreo.

## Phonon no arranca o no descarga

- Comprueba que `--features phonon` esté compilado (`./linux-seneschal.sh` lo incluye).
- Verifica que `PHONON_MODEL_DIR` contenga `config.json`, `tokenizer.json`,
  `model.q8.gguf` y `default-voice.safetensors`.
- Si falla la descarga con 401/403, acepta los términos CC BY-NC 4.0 en
  Hugging Face y exporta `HF_TOKEN`, o ejecuta `hf auth login`.
- `--list-voices` debe mostrar las 25 voces si el catálogo está instalado.
- El checkpoint español solo admite `PHONON_LANGUAGE=es`; el multilingual
  admite `en`, `fr`, `de`, `es` y `pt`.
- Phonon no tiene ajuste de velocidad; `KOKORO_SPEED` no le afecta.

## El micrófono no captura

- Revisa los permisos del sistema.
- Usa el nombre CPAL exacto; en Linux puede diferir del nombre comercial.
- Prueba sin Bluetooth para descartar el perfil HFP.
- Comprueba el nivel de entrada en el escritorio.
- Si has silenciado la entrada con un botón del dispositivo
  (`toggle_input_mute`), vuelve a pulsarlo o reinicia; revisa los logs de
  `device_controls`.

## Los botones del dispositivo de audio no hacen nada

- Ejecuta `seneschal --list-device-controls`: comprueba que el dispositivo
  aparece, qué botones expone y si es `[elegible]`. Si no es elegible, añade
  una subcadena de su nombre o `vendor:product` a
  `DEVICE_CONTROLS_DEVICE_FILTER` y reinicia.
- Si el dispositivo aparece pero no responde, revisa la pista de permisos de
  `seneschal_doctor` o `seneschal_help`: el usuario necesita leer
  `/dev/input/event*` (regla udev con `uaccess` o grupo `input`).
- Verifica que hay un binding en `device_controls_bindings` o
  `DEVICE_CONTROLS_BINDINGS`; sin binding, la pulsación solo se registra en el
  log como `Device button pressed`.
- Algunos botones propietarios no son usages HID estándar y el kernel no los
  traduce; no aparecerán en la lista de botones. Un botón HID/AVRCP es un
  toggle, no un estado absoluto de mute, y su LED no se sincroniza.
- El monitor no consume las teclas en exclusiva: el escritorio sigue
  recibiendo volumen/play-pause. HFP/HSP y LE Audio aún no están cubiertos.
- Recuerda que cambiar `device_controls_*` requiere reiniciar Seneschal.

## Transcripción vacía o incorrecta

- Revisa `VAD_MODEL` y `STT_URL`.
- Ajusta `VAD_START_THRESHOLD`, `VAD_END_THRESHOLD` y `VAD_SILENCE_MS`.
- Activa `STT_DUMP_DIR` y reproduce el WAV enviado.
- Para comparar tu voz real con la transcripción y el momento de respuesta del
  agente, activa `VOICE_CAPTURE_DIR=/tmp/opencode/voice-captures` al arrancar
  (ver [`voice-and-audio.md`](voice-and-audio.md#captura-local-de-sesión-para-diagnóstico)).
  Revisa `mic.wav`, `agent.wav` y `events.jsonl` de la carpeta de sesión.
- Confirma el idioma del servicio STT.
- Si el decodificado final devuelve texto vacío pero había un parcial en vivo
  completo, Seneschal promociona ese parcial a final para no perder el cierre
  de la frase. Revisa `VOICE_CAPTURE_DIR` si el problema se repite.

## Latencia alta

- Usa el perfil `command` para órdenes o mantén `conversation` y revisa la
  espera configurada. El presupuesto de `TURN_COMMIT_GRACE_MS` ya cuenta el
  cierre del VAD y el ASR desde el final del habla.
- Las señales `Mmm.` y «¿Quieres continuar?» y el tono de procesamiento están
  desactivados por defecto; si aparecen, revisa una configuración antigua o un
  fichero externo.
- La instalación conservadora usa `TURN_POLICY=legacy` e
  `INTERRUPTION_MODE=vad` y no activa Smart Turn. Si activas
  `conversation`/`adaptive` y `EOT_ACTIVATION_ENABLED=1` tras aprobar la
  evidencia de corpus, un EOT alto espera `TURN_COMMIT_GRACE_MS` (2000 ms por
  defecto), uno intermedio espera un punto intermedio hasta `TURN_MAX_HOLD_MS`
  y uno bajo agota `TURN_MAX_HOLD_MS` (3500 ms); un EOT alto no responde de
  forma instantánea. El cierre del VAD y el ASR ya consumen ~0,9 s de ese
  presupuesto; un parcial que coincide con el final no lo acorta. «Déjame
  pensar» mantiene el turno en silencio hasta que el usuario continúa.
  `VAD_SILENCE_MS` (600 ms por defecto) mantiene juntos los fragmentos cortos.
- Si activas `INTERRUPTION_MODE=adaptive`, el asistente atenúa su volumen al
  oír voz y usa los parciales en vivo para distinguir rellenos de
  interrupciones reales. Una orden explícita o tres o más palabras cancelan;
  una o dos palabras esperan al final. Con Nemotron hay parciales realtime si
  el servidor los soporta (`STT_REALTIME_PARTIALS=1`); sin ellos la decisión
  llega con el final.
- Si ves avisos de normalización del VAD con ganancias altas, comprueba el pico
  crudo y la prueba de micrófono antes de subir la ganancia física: la ganancia
  se calcula por probe de 200 ms y no es una medición del nivel del dispositivo.
- La transcripción de un segmento nuevo no debe interrumpir una respuesta en
  curso por una sola palabra dudosa: el volumen se atenúa y se espera al final.
- Revisa en los logs `performance` el cierre VAD, final ASR, commit, primer token
  y primer callback de audio por separado.
- Comprueba la latencia del LLM y del STT por separado.
- Evita cargar modelos pesados en la misma GPU que el LLM.
- Revisa si hay una consolidación en curso.

## Un ajuste no se aplica

- Si el origen es `environment`, una variable de entorno está ganando.
- Si el tier es `restart`, el sidecar debe reiniciarse.
- Si el campo no aparece en Settings, no forma parte del allowlist.
- Un parche inválido no escribe el archivo; revisa el error por campo.
- Un cambio preparado con `seneschal_manage` no se aplica hasta que se
  aprueba con `--approve-management` o Control. Si caducó, vuelve a prepararlo.
- Si la configuración cambió entre `prepare` y `apply`, el cambio se rechaza
  para evitar aplicar un diff obsoleto.

## MCP no aparece

- Comprueba la prioridad `MCPS`/`MCP_COMMAND` frente a `[[mcp_servers]]`.
- Revisa que el comando arranque manualmente.
- En modo concierge, los MCP base no se exponen al modelo de voz.
- Reinicia tras cambiar la configuración.

## Un plugin no se activa

- Confirma que la ruta apunta a un directorio con `plugin.toml` o a un `.toml`.
- Revisa el nombre en `active_plugin`.
- En esta versión, añadir un plugin nuevo requiere reiniciar.
- Un plugin con `prompt.mode = "replace"` puede cambiar el comportamiento por
  completo; actívalo solo si confías en él.

## El concierge no encuentra un especialista

- Comprueba que el agente esté en `[[agents]]` y que su modo sea válido.
- Para Herdr, confirma `HERDR_ENV=1` y que `herdr` esté en `PATH`.
- Pide `deep_task_control` con `status` para ver si la tarea sigue activa.
- Si el especialista falló, el concierge no repetirá ciegamente la tarea.
