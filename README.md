# PeaceEmu-NES

Cœur d'émulation Nintendo Entertainment System (NES) écrit en Rust pour le projet [PeaceEmu](https://github.com/Likounsee/PeaceEmu).

- **Code du module :** [NES/](NES/)
- **État et limites :** [NES/README.md](NES/README.md)
- **Architecture :** [NES/docs/ARCHITECTURE.md](NES/docs/ARCHITECTURE.md)
- **Références et politique de réutilisation :** [NES/docs/REFERENCE_IMPLEMENTATIONS.md](NES/docs/REFERENCE_IMPLEMENTATIONS.md)
- **Tests :** [NES/tests/README.md](NES/tests/README.md)

## État du projet

Le dépôt contient un cœur Rust fonctionnel en cours de développement : CPU Ricoh 2A03, bus mémoire, cartouches et plusieurs mappers iNES, PPU, APU, contrôleurs, machine et API de session. Un exécutable de test Windows est également présent dans `NES/src/bin/peaceemu-nes-desktop.rs`.

**Avancement estimé du cœur : 82 % (estimation d'ingénierie, actualisée le 10 décembre 2026).** Ce chiffre n'est ni un taux de compatibilité des jeux ni une couverture de tests. Les limites principales restent la précision cycle par cycle du CPU, le pipeline 2C02 par dot, le timing/arbitrage DMC, les variantes de cartes et la validation complète dans l'application PeaceEmu.

### Capacités actuelles (résumé)

- CPU 2A03 : les 256 octets d'opcode ont un chemin d'exécution défini (instructions officielles, non officielles prises en charge et JAM) ; la couverture des opcodes ne signifie pas une précision cycle-exacte.
- Bus avec RAM miroir, registres matériels, deux manettes série, DMA OAM et accès DMC initial.
- Parseur iNES legacy et plusieurs mappers implémentés localement ; la liste précise, les variantes et les limites NES 2.0 sont détaillées dans [NES/README.md](NES/README.md).
- PPU avec registres, mémoire vidéo, timing de balayage et rendu progressif 256×240 ; plusieurs opérations sont synchronisées par dot, mais le pipeline 2C02 complet n'est pas encore reproduit.
- L'évaluation des sprites est désactivée sur la pré-scanline 2C02, mais les fetchs de sprites restent actifs et consomment les huit slots de secondaire OAM conservés depuis la dernière ligne visible. La ligne 0 peut donc réutiliser ces données résiduelles ; le détecteur de sprite 0 reste neutralisé pour cette transition.
- L'évaluation OAM démarre maintenant à l'adresse exacte indiquée par OAMADDR au dot 65, y compris les démarrages au milieu d'un sprite et la copie qui traverse une frontière d'entrée OAM.
- Le compteur de sprites OAM est bien limité à six bits : il reboucle de l'entrée 63 à l'entrée 0 et ne termine l'évaluation qu'après avoir parcouru les 64 entrées depuis son point de départ.
- APU avec génération audio approximative, séquenceur de frame et premier DMC.
- Machine/session exposant frames, PCM, entrées et accès à la RAM batterie.

**NES 2.0 est pris en charge partiellement, pas de manière générale.** Des chemins explicites existent pour NROM, MMC1, UxROM, CNROM, MMC3, Mapper 8, MMC2, MMC4, GxROM et Camerica, avec des limites de tailles ROM/RAM et de sous-mappers propres à chaque carte. Les autres mappers et variantes non explicitement gérés sont rejetés ; ne pas annoncer une compatibilité NES 2.0 complète.

## Vérifications locales

Depuis la racine du dépôt :

```sh
cargo fmt --manifest-path NES/Cargo.toml -- --check
cargo test --manifest-path NES/Cargo.toml --locked
cargo clippy --manifest-path NES/Cargo.toml --all-targets --locked -- -D warnings
cargo build --manifest-path NES/Cargo.toml --bin peaceemu-nes-desktop --release --locked
```

Le dépôt contient des workflows de vérification dans `.github/workflows/`. Le statut doit être vérifié directement dans [GitHub Actions](https://github.com/Likounsee/PeaceEmu-NES/actions). La validation complète du 7 novembre 2026 (NES module CI, exécution `42419984382`) a réussi sur Windows et Linux : tests Rust, diagnostics Blargg CPU/PPU étendus, suites expérimentales APU/PPU/MMC3, tests DMA/dummy-write, Clippy et compilation Release. Une CI verte confirme ces vérifications automatisées, pas la compatibilité de tous les jeux.



### Changements vérifiés le 10 décembre 2026

- Validation des 256 valeurs d'opcode : un test dédié vérifie que chaque octet possède un chemin d'exécution défini sur un CPU frais. Cela ne certifie pas l'exactitude de chaque opcode non officiel ni le timing matériel exact.
- CPU/RMW : matrice de 42 cas couvrant les six familles composites non officielles et les sept modes d'adressage ; elle vérifie les lectures factices, les écritures de l'ancienne puis de la nouvelle valeur et les cycles nominaux. Tests confirmés sur stable et Rust 1.78.
- MMC2/MMC4 : ajout d'un test couvrant tous les octets des quatre plages de déclenchement des latches CHR, pour les mappers 9 et 10 ; la nouvelle régression a passé `cargo test` sur Rust stable et Rust 1.78 ; les vérifications Windows et diagnostics ROM restent suivis séparément.
- Validation de l'entrée machine : une phase de démarrage PPU invalide renvoie une erreur typée au lieu de provoquer un panic.
- APU : correction de trois boucles signalées par Clippy, sans changement de comportement attendu.
- PPU : correction d'une boucle de test signalée par Clippy.
- PPU/pré-rendu : correction du chemin de fetch des sprites sur la ligne 261 pour consommer la secondaire OAM conservée, sans relancer l'évaluation primaire ; tests dédiés pour l'affichage potentiel sur la ligne 0 et l'absence d'overflow.
- CI « NES core checks » : réussite sur Rust stable, Rust 1.78 et compatibilité Windows pour le commit précédent au lot MMC2/MMC4. La nouvelle régression a passé les tests sur stable et Rust 1.78. Les vérifications Windows du package racine et la CI diagnostique du module (ROM CPU/PPU/APU/MMC3 et build desktop) restent suivies séparément ; consulter GitHub Actions pour leur état attaché au commit correspondant.

Voir [les commits récents](https://github.com/Likounsee/PeaceEmu-NES/commits/NES) et [GitHub Actions](https://github.com/Likounsee/PeaceEmu-NES/actions) pour les résultats attachés aux commits.

## Version et publication

Les manifestes racine et `NES/Cargo.toml`, ainsi que `Cargo.lock`, sont alignés sur `1.0.0`. La validation technique de la version est terminée ; la publication GitHub reste déclenchée par le tag `nes-module-1.0.0`, qui construit le binaire Windows et son fichier SHA-256. Voir [RELEASE_NOTES_v1.0.0.md](RELEASE_NOTES_v1.0.0.md). Le projet conserve Rust 1.78 comme MSRV déclarée ; `NES/rust-toolchain.toml` utilise le canal `stable`.

## ROM et licences

Ne commitez aucune ROM commerciale ni aucun fichier de jeu dont la redistribution n'est pas autorisée. Utilisez des homebrews ou des suites de test dont la licence permet explicitement leur utilisation. Toute reprise de code tiers doit être documentée avec sa provenance, sa licence et les notices requises.
