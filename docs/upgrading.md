# Upgrading

Pull the new image and start it again:

```bash
docker compose pull
docker compose up -d
```

Make a [backup](backups.md) first. `latest` is the newest version. To stay on one, use its tag, such as `4.1.1.0-…`, from the [list of images](https://github.com/xdccgetarr/xdccgetarr/pkgs/container/xdccgetarr).

## From 4.0

- If you began a restore in System › Backup, let the old version finish it before you update: start it once more, until you can log in. The new version drops a restore that it did not prepare.
- Set the **Speed Limit** again (Settings › General), if you had one.
- Look in the log for a **file handler** with a wrong expression: a few rare forms are no longer understood.
- A `log4net.xml` in the data folder is no longer read. Delete it.
- XG no longer uses `HTTP_PROXY` and `HTTPS_PROXY`.

## The compose file of the repository

It now mounts `./downloads` at `/downloads`. If you use it and update it, set the Download Folder to `/downloads` in Settings › Downloads, or keep your old volume line.

## From 3.4 or 3.5

The points for 4.0 count here too. Your username is `xdccgetarr`, with the password you had.

Backups from those versions hold your web password in plain text, and so does an `xg.config.pre-restore` of that time. Delete them when you no longer need them.

## From an early 4.0

If you had *Disabled for Trusted Networks*, look at Settings › General › Security: it is now *Disabled for Local Addresses*, and stays on only if Allowed Hosts is set. Trusted Networks is now the list of your reverse proxies.

## From 3.3

XG no longer reads the old `xgobjects.db4o`. Go through 3.4 once:

1. Start XG 3.4.0.0 on your data folder.
2. Wait for `imported into xgobjects.sqlite` in the log, then stop it.
3. Start the current version.

From 3.2, start with XG 3.3.3.2. From 2.x or older, start with an empty folder.

## Back to an older version

Stop XG and start the old image on the same folder. 4.0 needs nothing else.

3.5 and 3.4 don't know the hashed password: before you start them, in `xg.config` put your password into `Password` in plain text and empty `PasswordSalt`. Never leave `Password` empty: the old version would then let anyone in. Now start the old image.
