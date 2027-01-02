# Guía de usuario de Seneschal

Seneschal es un asistente de voz que escucha, conversa y delega trabajo
pesado a especialistas externos. Esta guía explica cómo usarlo y cómo está
configurado en la instalación actual.

Preguntas naturales que puedes hacerle:

- «¿Cómo cambio la voz?»
- «¿Qué modos de escucha tienes?»
- «¿Qué especialistas tienes configurados?»
- «¿Por qué no se aplica este ajuste?»
- «¿Qué herramientas tienes ahora mismo?»

Seneschal consulta esta guía y una instantánea del runtime antes de
responder. Cuando algo no esté documentado o no esté disponible en la
instalación, debe decirlo en vez de inventarlo.

## Temas

- `getting-started`: arranque, requisitos y primeras pruebas.
- `listening-modes`: modo activo, ambiente, palabra de activación y turnos.
- `voice-and-audio`: micrófono, altavoz, botones del dispositivo de audio, STT, TTS y latencia.
- `models-and-providers`: LLM, STT, TTS, modelos locales y servicios.
- `settings`: configuración, precedencia, aplicación en caliente y reinicio.
- `memory-and-personalization`: perfil, reglas, recuerdos y consolidación.
- `tools-and-specialists`: herramientas de voz, concierge y especialistas.
- `scheduling`: temporizadores, recordatorios, alarmas, recurrencia, DND y notas rápidas.
- `presentation-board`: tablero web de resultados del conserje, acceso y seguridad.
- `skills`: skills nativas, formato, uso y aprobación de cambios.
- `integrations`: MCP, plugins y agentes externos.
- `control-and-desktop`: Control API, escritorio, revisión de memoria/tareas y onboarding.
- `troubleshooting`: diagnóstico de problemas frecuentes.

## Estado de esta guía

La guía describe únicamente funciones disponibles en el binario. Las
capacidades efectivas pueden variar según las features compiladas y la
configuración; para eso existe la acción `capabilities` de la herramienta
`seneschal_help`.
