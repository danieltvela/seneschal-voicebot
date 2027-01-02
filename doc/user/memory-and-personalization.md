# Memoria y personalización

Seneschal usa cuatro archivos Markdown como fuente de verdad del contexto
personal:

- `SENESCHAL.md`: prompt base y personalidad.
- `USER_PROFILE.md`: hechos del usuario con confianza.
- `INMUTABLE_RULES.md`: correcciones que debe seguir siempre.
- `MEMORIES.md`: recuerdos de larga duración.

Se leen del disco al arrancar y se releen completos cada vez que se reconstruye
el prompt vivo: al restaurar la sesión, al aplicar ajustes en caliente, al
cambiar de plugin y durante la consolidación. El prompt no se guarda en la base
de datos. Son datos personales y están ignorados por git.

## Ubicación

Cada archivo se resuelve primero en el directorio de trabajo y después en el
directorio del archivo de configuración. La copia local gana. Las escrituras
van siempre al directorio de trabajo, de modo que los valores empaquetados no
se modifican.

## Formato del perfil

```markdown
# User Profile

## name
<!-- confidence: 1.00 -->
Daniel

## city
<!-- confidence: 0.80 -->
Madrid
```

Cada entrada empieza por `## clave`. La confianza es opcional; si falta, se
asume `1.0`. Solo se inyectan las entradas con confianza suficiente.

## Reglas inmutables

```markdown
# Immutable Rules

## name
Llámame Daniel.

## units
Usa siempre el sistema métrico.
```

Cada regla tiene confianza implícita `1.0` y se inyecta como
`[IMMUTABLE RULES]`.

## Recuerdos

```markdown
# Memories

## Memory 1 — project
Trabajando en el asistente de voz Seneschal.
```

Las categorías son `general`, `project`, `preference`, `decision` y
`relationship`. Los identificadores deben ser únicos y positivos. Se inyectan
todas las entradas activas del fichero; el presupuesto de memoria avisa si el
bloque crece demasiado.

## Presupuesto de memoria

El almacenamiento no se recorta: `MEMORIES.md` conserva todas las entradas.
Lo que tiene presupuesto es el bloque que se inyecta en el prompt.
`MEMORY_BUDGET_PCT` (20 % por defecto) reserva ese porcentaje de
`LLM_CONTEXT_TOKENS` para `[USER PROFILE]` + `[MEMORIES]`. Si el bloque
supera el presupuesto, Seneschal avisa; `0` desactiva el aviso.

## Consolidación

Cuando el contexto se acerca al límite, Seneschal resume turnos antiguos y
extrae hechos y recuerdos. La consolidación puede ser anunciada o silenciosa
en periodos de inactividad. S-DREAM consolida en frío y archiva los resultados.

## Edición y confirmación

Puedes pedir al concierge que recuerde, olvide o corrija algo. La herramienta
`personal_context` escribe en estos archivos mediante el mismo almacén atómico
y reconstruye el prompt para el siguiente turno:

- `profile`: hecho del perfil con confianza.
- `remember`: recuerdo nuevo con categoría y confianza.
- `rule`: corrección permanente.
- `forget`: elimina un recuerdo por id.
- `list`: muestra el contexto actual con origen y confianza.

Todas las escrituras (`profile`, `remember`, `rule`, `forget`) pasan por la
misma política de permisos que el calendario, los recordatorios y los mensajes
externos: requieren confirmación humana explícita (aprobación en Control o
escritorio, o respuesta por voz a la solicitud pendiente) antes de tocar los
archivos. Si la confirmación caduca (120 s por defecto, configurable con
`SENESCHAL_ACTION_APPROVAL_TIMEOUT_SECS`), la escritura se deniega y no se
modifica nada.

Cada cambio guarda su **origen** (`user`, `web`, `file`, `buzz`, `migration` o
`unknown`) y su **confianza** en el archivo:

```markdown
## Memory 1 — preference
<!-- origin: user -->
<!-- confidence: 0.80 -->
Prefiere respuestas breves.
```

Si el contenido procede de la web, un archivo leído o un mensaje de Buzz, se
marca como **no confiable**; cualquier escritura derivada de él exige
confirmación humana y la solicitud de aprobación lo indica explícitamente.

## Auditoría y reversión

Cada decisión y cada cambio aplicado se guarda en la auditoría durable
(`action_audit`), que sobrevive a reinicios. Las aprobaciones pendientes de un
proceso anterior se deniegan al arrancar (fail-closed).

Desde la vista **Review** del escritorio o desde Control puedes:

- revisar perfil, reglas y recuerdos con su origen y confianza;
- ver las acciones aplicadas y si se pueden revertir;
- revertir un cambio de memoria (restaura el valor anterior o elimina la
  entrada creada) mediante `POST /control/actions/{id}/revert`.

Son escrituras reales y solo deben usarse cuando el usuario lo pida. Para
cambiar el prompt base `SENESCHAL.md` se sigue editando el archivo; esa edición
asistida queda para una fase posterior.
