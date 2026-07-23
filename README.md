# Auto Download YouTube Playlist

Application Rust en ligne de commande et en mode interactif pour télécharger une vidéo ou une playlist YouTube en MP3 ou MP4.

```text
yt-dlp
→ fichier temporaire isolé
→ conversion MP3 ou fusion/remux MP4 avec FFmpeg
→ validation
→ fichier final
```

CUDA n’est pas utilisé et n’est pas requis. Aucun GPU NVIDIA n’est nécessaire. Le téléchargement et les conversions actuelles utilisent yt-dlp, FFmpeg et le CPU.

## Fonctionnalités confirmées

- vidéo unique et playlist ;
- MP3 128k, 192k, 256k ou 320k ;
- MP4 480p, 720p, 1080p, 1440p, 2160p ou meilleure disponible ;
- dossier de sortie configurable, noms nettoyés avec ID et qualité demandée ;
- reprise exacte des fichiers non vides par ID, format et qualité ;
- retries bornés, fragments concurrents et pool borné pour les playlists ;
- profils `auto`, `safe`, `balanced` et `fast`, avec overrides manuels ;
- résolution prioritaire de yt-dlp/FFmpeg à côté du programme, puis via `PATH` ;
- mode interactif sans argument et CLI avec arguments.

L’autoconfiguration utilise uniquement le nombre de CPU logiques. Elle ne mesure ni la bande passante, ni le disque, ni le GPU. Les limites sont 1–8 jobs, 1–8 fragments, 1–16 threads FFmpeg et 0–10 retries supplémentaires. Les overrides manuels ont priorité.

## Plateformes

| Plateforme | État |
|---|---|
| Windows x86_64 | Validé localement |
| Linux x86_64 | Préparé par script et CI ; non validé localement |
| macOS x86_64 | Préparé par script et CI ; non validé localement |
| macOS Apple Silicon | Préparé par script et CI native ; non validé localement |
| Linux aarch64 | Non supporté |

Un futur succès CI valide la compilation sur son runner, pas toutes les machines.

## Démarrage et CLI

Conservez `yt-dlp`, `ffmpeg` et `ffprobe` à côté du binaire portable, ou rendez-les accessibles dans le `PATH`.

```powershell
.\auto_download_ytb_playlist.exe
.\auto_download_ytb_playlist.exe --format mp3 --quality 320k --output downloads --performance auto --jobs 3 --concurrent-fragments 4 --ffmpeg-threads 1 --retries 3 "URL"
```

```bash
chmod +x auto_download_ytb_playlist yt-dlp ffmpeg ffprobe
./auto_download_ytb_playlist
```

Options réelles :

- `--format mp3|mp4` ;
- `--quality 128k|192k|256k|320k` pour MP3, ou `480p|720p|1080p|1440p|2160p|best` pour MP4 ;
- `--output PATH` ;
- `--performance auto|safe|balanced|fast` ;
- `--jobs 1..8` ;
- `--concurrent-fragments 1..8` ;
- `--ffmpeg-threads 1..16` — MP3 uniquement ;
- `--retries 0..10` — tentatives supplémentaires ;
- `--use-system-certs` — magasin système, vérification TLS conservée ;
- `--help`.

```text
Titre [video-id] [320k].mp3
Titre [video-id] [1080p].mp4
Titre playlist [playlist-id]/01 - Titre [video-id] [320k].mp3
```

Le suffixe vidéo représente la qualité demandée ; la résolution disponible peut être inférieure.

## Archives, compilation et packaging

- Windows : extraire le ZIP et lancer l’EXE.
- Linux : extraire le `.tar.gz`, appliquer les permissions et consulter les dépendances `ldd` du packaging.
- macOS : extraire, appliquer les permissions et utiliser l’autorisation ponctuelle proposée par Gatekeeper si l’archive est fiable. Les binaires ne sont ni signés ni notariés. Ne désactivez pas Gatekeeper globalement.

Rust stable et Cargo suffisent pour compiler l’application, qui n’utilise aucune crate externe :

```bash
cargo build --release
```

Les opérations réelles nécessitent yt-dlp et FFmpeg. Les packages sont construits par `scripts/build-portable.ps1`, `scripts/build-portable-linux.sh` et `scripts/build-portable-macos.sh`. Ils collectent versions et SHA-256 ; Linux inspecte `file`/`ldd`. FFmpeg macOS provient de Homebrew : la version est enregistrée, mais le processus n’est pas totalement reproductible.

## Dépannage

- **yt-dlp ou FFmpeg absent** : placez-les à côté de l’application ou dans le `PATH`.
- **Erreur SSL** : essayez `--use-system-certs` avec un magasin correctement configuré ; TLS n’est pas désactivé.
- **HTTP 403** : réduisez profil, jobs ou fragments et mettez yt-dlp à jour.
- **Vidéo privée ou indisponible** : yt-dlp doit disposer des accès requis ; l’application ne contourne pas les restrictions.
- **Fichier déjà présent** : le même ID, format et libellé de qualité est ignoré s’il est non vide.
- **Gatekeeper** : utilisez l’autorisation ponctuelle macOS, jamais une désactivation globale.
- **Linux** : consultez `ldd` dans le journal du packaging.
- **Runtime JavaScript** : aucun runtime JavaScript yt-dlp n’est embarqué ; certaines extractions peuvent en nécessiter un séparé.

## Cadre légal et licences

Téléchargez uniquement les contenus pour lesquels vous disposez des droits ou autorisations nécessaires et respectez les conditions des services. Cet outil n’est pas un moyen de contourner des protections.

Aucune licence open source n’a encore été choisie pour ce projet ; aucun droit de réutilisation du code ne doit être supposé. Les notices de yt-dlp et du build FFmpeg distribué sont dans `portable/licenses/`. Le packaging refuse de produire une archive si la licence FFmpeg correspondante manque.
