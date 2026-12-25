# Tablero de presentación

El Tablero de presentación es una página web de solo lectura que muestra en
tiempo real el contenido que prepara el conserje (deep worker). Es opcional y
está desactivado si no se configura `PRESENTATION_PORT`.

## Cuándo se usa

Cuando el conserje termina una tarea con éxito, su resultado completo se
publica automáticamente como texto en el tablero, aunque supere el límite de
32 KiB que usa Control para sus eventos. La respuesta hablada y el historial de
voz no cambian.

Además, el conserje dispone de la herramienta `present_content` para publicar
entregables más ricos antes de terminar la tarea:

- texto plano;
- Markdown;
- HTML estático saneado;
- enlaces HTTP(S);
- medios pequeños en base64 (imágenes, audio, vídeo o PDF).

Si una misma tarea publica contenido explícito, el texto final no lo
sobreescribe. Los errores, cancelaciones y tiempos agotados no generan
documentos automáticos.

## Acceso desde el navegador

Con el puerto configurado, abre `http://<host>:<puerto>/presentation/` en un
navegador o iPad y introduce el token de acceso. La sesión usa una cookie
HttpOnly y SameSite estricta; el token no se pasa por la URL.

El tablero usa Server-Sent Events (SSE): las publicaciones y actualizaciones
aparecen sin recargar la página. Si el navegador se reconecta o se pierde un
evento, la interfaz vuelve a pedir una instantánea completa. El modo «Seguir lo
último» mantiene seleccionado el documento más reciente; si abres uno antiguo,
deja de saltar automáticamente.

## Configuración

- `PRESENTATION_PORT` (o `presentation_port`): puerto dedicado. Sin valor, el
  tablero está desactivado.
- `PRESENTATION_HOST` (o `presentation_host`): por defecto `127.0.0.1`. Usa
  `0.0.0.0` solo en una LAN de confianza o detrás de un túnel privado.
- `PRESENTATION_ACCESS_TOKEN` (o `presentation_access_token`): obligatorio al
  activar el puerto, con al menos 32 caracteres. Es un secreto: no aparece en
  `seneschal_help`, en la instantánea de capacidades ni en los registros.

El puerto del tablero es independiente de `CONTROL_PORT` y no expone ninguna
ruta `/control/*`. Para acceso remoto seguro, prefiere un túnel privado con
HTTPS (por ejemplo Tailscale Serve) o reenvío SSH; no lo publiques en Internet
sin protección.

## Seguridad y retención

El HTML y el Markdown del agente se consideran contenido no confiable:
Markdown se renderiza con un parser y se sanea; HTML se sanea con una lista
blanca; ambos se muestran en un iframe aislado con CSP estricta y sin scripts.
Los enlaces externos se validan como HTTP(S) y no se descargan en el servidor.
Los formatos binarios desconocidos se ofrecen como descarga.

El almacenamiento es en memoria y está acotado por número de documentos y
bytes. Los documentos sobreviven a una recarga del navegador, pero no al
reinicio del proceso Seneschal.
