# savewatch

Automatic, timestamped backups of DOS game saves while you play.

Many DOS games only have one save slot. `savewatch` watches the save
directory and copies every matching save file into a new timestamped folder
whenever the game saves.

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

Patterns ignore case, just like DOS.

## Behaviour

- All matching files are snapshotted together, since a save is often spread
  over several files.
- It waits for 2 seconds of quiet after a write, so one save makes one backup.
- A backup that would be identical to the previous one is skipped.
- When the wrapped command exits, it checks once more, and then exits with
  that command's exit code.

## License

MIT
