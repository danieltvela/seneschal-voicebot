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
- medios pequeños en base64 (imágenes, audio, vídeo o PDF);
- archivos locales en la zona de intercambio de la tarea mediante
  `type="file"` y una ruta relativa;
- medios en una URL HTTP(S) pública directa mediante `type="remote_file"`:
  Rust los descarga y publica sin delegar en OpenCode/Hermes ni pasar base64
  por el chat;
- diagramas Mermaid mediante `type="mermaid"` y `source` con el código: Rust
  los renderiza y guarda el código fuente para futuras ediciones.

Para una URL directa a una imagen, audio, vídeo o PDF, el conserje usa
`present_content type="remote_file"`. La descarga solo admite HTTP(S) público
(bloquea localhost, rangos privados y redirecciones peligrosas), respeta el
límite de tamaño del tablero y toma el MIME del servidor.

Para diagramas Mermaid, el conserje usa `present_content type="mermaid"` con el
código en `source`. El tablero guarda ese código junto al documento, de modo
que una petición posterior de cambios puede listar los documentos
(`action="list"`), leer el código guardado (`action="read"`), modificarlo y
republicar con el mismo `document_id` sin depender de archivos temporales ni de
OpenCode.

Para imágenes, audio, vídeo o PDF ya descargados o generados por un
especialista, el conserje usa la zona de archivos de la tarea
(`data/{env}/presentation-staging/<id-de-tarea>`) en lugar de leer el binario o
convertirlo a base64 dentro del prompt. El especialista guarda el archivo
original en esa carpeta y Rust valida la ruta y lo publica directamente en el
tablero. Al arrancar se limpian restos de staging de ejecuciones anteriores.
Esto elimina la cadena de compresión para encajar la imagen en el límite de
lectura y en el presupuesto de salida del modelo.

Si una misma tarea publica contenido explícito, el texto final no lo
sobreescribe. Los documentos explícitos pueden actualizarse desde tareas
posteriores con `document_id`: el conserje consulta la lista y la fuente guardada
y publica una nueva versión del mismo documento. Los errores, cancelaciones y
tiempos agotados no generan documentos automáticos.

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
reinicio del proceso Seneschal. Los archivos de la zona de intercambio se
borran tras publicarlos o al terminar la tarea; no se aceptan rutas absolutas,
`..` ni enlaces simbólicos que salgan de la carpeta de la tarea.
