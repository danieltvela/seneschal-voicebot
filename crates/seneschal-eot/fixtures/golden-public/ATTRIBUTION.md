# Public golden corpus attribution — Google FLEURS

This directory or snapshot pins a small deterministic subset of the
[Google FLEURS](https://huggingface.co/datasets/google/fleurs) public
speech corpus, distributed under **CC BY 4.0**.

- Source: https://huggingface.co/datasets/google/fleurs
- Pinned revision: `70bb2e84b976b7e960aa89f1c648e09c59f894dd`
- License: CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/)
- Paper: https://arxiv.org/abs/2205.12446
- Citation: Conneau, Alexis; Ma, Min; Khanuja, Simran; Zhang, Yu; Axelrod, Vera; Dalmia, Siddharth; Riesa, Jason; Rivera, Clara; Bapna, Ankur. FLEURS: Few-shot Learning Evaluation of Universal Representations of Speech. arXiv:2205.12446, 2022.

FLEURS is read speech recorded by Google; it is not human-consented
assistant conversation or Smart Turn EOT/barge-in evidence. Audio files
are materialized by `scripts/fetch-public-golden.py` and are not
committed to this repository.

## Source files

- `README.md` — `https://huggingface.co/datasets/google/fleurs/resolve/70bb2e84b976b7e960aa89f1c648e09c59f894dd/README.md` — SHA-256 `688f79f2a5c731af3796e9f683eb02f9b3f09d040decd8c5625d0f37098e71c6`
- `data/es_419/test.tsv` — `https://huggingface.co/datasets/google/fleurs/resolve/70bb2e84b976b7e960aa89f1c648e09c59f894dd/data/es_419/test.tsv` — SHA-256 `d107a93a4f54a18ac25cd470bb4cdadce14fb075b0c1d1542258e274d209ec09`
- `data/es_419/audio/test.tar.gz` — `https://huggingface.co/datasets/google/fleurs/resolve/70bb2e84b976b7e960aa89f1c648e09c59f894dd/data/es_419/audio/test.tar.gz` — streamed subset; individual source WAV SHA-256 hashes in recordings
- `data/en_us/test.tsv` — `https://huggingface.co/datasets/google/fleurs/resolve/70bb2e84b976b7e960aa89f1c648e09c59f894dd/data/en_us/test.tsv` — SHA-256 `74c046239374deeb60fa63f258f907388093a32bcaa3140965f70ef05c79f7ca`
- `data/en_us/audio/test.tar.gz` — `https://huggingface.co/datasets/google/fleurs/resolve/70bb2e84b976b7e960aa89f1c648e09c59f894dd/data/en_us/audio/test.tar.gz` — streamed subset; individual source WAV SHA-256 hashes in recordings

## Recordings

| Recording | Language | Source audio | Duration (ms) | Canonical SHA-256 | Transcript |
|---|---|---|---|---|---|
| `fleurs-es-419-0001` | es | `1001146817223348054.wav` | 12840 | `7cf1568a19e1c36fc2477bf09cd029a7c00cc6001ca365fd962a6388daee072e` | Se recomienda enfáticamente a los viajeros que se informen sobre cualquier riesgo de clima extremo en el área que visitan, dado que ello puede afectar sus planes de viaje. |
| `fleurs-es-419-0002` | es | `10050510856477907332.wav` | 21360 | `1c694cd72342eaa87ac37abf58beb2d8d35ed45b69fb86060af14d2df3c03fcd` | El uso adecuado de los blogs «puede empoderar a los alumnos para que sean más analíticos y críticos, a través de la respuesta activa a los contenidos de internet, pueden definir sus posturas en el contexto de los escritos de otros, además de establecer sus perspectivas sobre temas específicos» (Oravec, 2002). |
| `fleurs-es-419-0003` | es | `1008205615316519958.wav` | 9720 | `c3c06abb147193501b980e1607472c89d53c5f7ca709c732d15cc174d2899637` | Fue tanta la cantidad de gente que se concentró, que no todos pudieron acceder al funeral en la Plaza de San Pedro. |
| `fleurs-es-419-0004` | es | `10084850086754329587.wav` | 8580 | `9ba1e4f8b06c4fe95f8ecc9679612624d6a013594d30b5e4db86a70f63a4b1b5` | Esto parece tener sentido, ya que en la Tierra no se percibe su movimiento, ¿cierto? |
| `fleurs-en-us-0001` | en | `1003119935936341070.wav` | 10560 | `2534b7925ac5791bdac1687c3ccdde99ca390773db3f4eb8023119fd5d94e4a9` | However, due to the slow communication channels, styles in the west could lag behind by 25 to 30 year. |
| `fleurs-en-us-0002` | en | `10052240106321793346.wav` | 8760 | `44de1bd6a81909a493064887ffd49dc146f6450e5f0911363449e27fd1357402` | All nouns, alongside the word Sie for you, always begin with a capital letter, even in the middle of a sentence. |
| `fleurs-en-us-0003` | en | `10167324587744183095.wav` | 11460 | `7279a48a6b2a031c4c565c6d17c363b7b202d1aa0c3aaf63b67d44e8fd190a93` | To the north and within easy reach is the romantic and fascinating town of Sintra and which was made famous to foreigners after a glowing account of its splendours recorded by Lord Byron. |
| `fleurs-en-us-0004` | en | `10197164397713068203.wav` | 5760 | `defa7713ad42e8c7047e2880adbf165874e2e2d1359b187d6c2fb972e23a0c49` | The cabbage juice changes color depending on how acidic or basic (alkaline) the chemical is. |
