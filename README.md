# savewatch

Automatic, timestamped backups of DOS game saves while you play.

Many DOS games only have one save slot. `savewatch` watches the save
directory, including its subfolders, and copies every matching save file into
a new timestamped folder whenever the game saves.

## Usage

Wrap your DOSBox command:

```sh
savewatch ~/Games/Wizardry6/drives/c ~/Games/Wizardry6/backups -p '*.DBS' \
    -- dosbox -conf ~/Games/Wizardry6/dosbox.conf
```

This produces backups like:

```
backups/
├── 20261212-201503/   # state before the game started
│   └── SAVEGAME.DBS
└── 20261212-203117/
    └── SAVEGAME.DBS
```

Leave out `-- <command>` to watch until you press Ctrl-C.

## Options

| Option              | Meaning                                                    |
| ------------------- | ---------------------------------------------------------- |
| `-p, --pattern`     | Save files to back up, e.g. `'*.SAV'`. Repeatable.          |
| `-x, --exclude`     | Files to ignore, e.g. `'*.LOG'`. Repeatable.                |
| `-k, --keep N`      | Keep only the newest N backups (env: `SAVEWATCH_KEEP`).     |
| `--max-depth N`     | Look at most N subfolder levels deep (`0`: top folder only). |
| `--non-recursive`   | Ignore subfolders. Same as `--max-depth 0`.                 |

Patterns ignore case, just like DOS. They match the file name only, so
`'*.SAV'` also finds `SAVE01/GAME.SAV`.

## Behaviour

- All matching files are snapshotted together, since a save is often spread
  over several files.
- Subfolders are searched too, and the backup keeps the folder structure,
  e.g. `20261212-203117/SAVE01/GAME.SAV`. Use `--max-depth` or
  `--non-recursive` to limit this.
- The backup folder may sit inside the save folder; it is never backed up
  itself. Symlinked folders are not followed.
- It waits for 2 seconds of quiet after a write, so one save makes one backup.
- A backup that would be identical to the previous one is skipped.
- When the wrapped command exits, it checks once more, and then exits with
  that command's exit code.

## License

MIT
