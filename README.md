
DISCLAIMER:
This is fully AI coded project.

---
# KioskSes
A Linux service for spawning persistent terminal sessions and sending input/receiving output concurrently by multiple clients.

The tool provides a manager daemon that can be running as root (supporting running sessions as different users) or
as a regular user (only can spawn sessions as the user). The daemon manages multiple terminal sessions identified by 
name (for example "minecraft") and dedicated TUI clients attach to access the terminal. 

It features: an automatic process restart system, an auto-start system (to start a task on the daemon start),
running processes as specific users (only if the daemon runs as root), a fine-grained permission system (allowing 
specific users to have access to specific parts or settings of a session).

## Installation
### AlmaLinux 8
Install the package.
 ```bash
   sudo dnf install -y https://github.com/janstrakowski/kioskses/releases/download/0.1.0/kioskses-0.1.0-1.el8.x86_64.rpm
 ```

 Enable the service.
  ```bash
   sudo systemctl enable --now kioskses
   sudo systemctl status kioskses
 ```

## Basic Usage
### Spawning a Session
```bash
kioskses open name
```
A session is opened. It is empty, you must specify the program to run later.
### Attaching a Terminal
```bash
kioskses enter name
```
Opens a TUI client for session name.
<img width="1225" height="1378" alt="image" src="https://github.com/user-attachments/assets/22105f06-bed4-48eb-b4de-75db808ceb76" />
<img width="1225" height="1378" alt="image" src="https://github.com/user-attachments/assets/25002c8a-caff-4cba-afae-3f13ecea5648" />

### Starting the First Program
`exec command args...` or `shell` for the default shell in KioskSes "BIOS".
<img width="1225" height="1378" alt="image" src="https://github.com/user-attachments/assets/fb6d6030-20ff-476c-9985-8001ae4b0261" />

It runs in a TUI. Scroll with your mouse wheel.
<img width="1225" height="1378" alt="image" src="https://github.com/user-attachments/assets/da9269a7-8b49-4c1a-a701-ac187737394f" />

The session persists even after your terminal is closed.

### Automatic restarts
In KioskSes "BIOS" or as a CLI subcommand use `retry ...`. `retry on/off` turns on/off the feature for a session.
```
$ kioskses retry <name> on
or
retry on
in "BIOS"
```

`retry times <max_retries>` limits the number of retries. 3 by default.

`retry delay <ms>` delay between the process going down and a retry.

### Autostart
A session can start with the start of the daemon (usually the start of the OS). `autostart on/off` in "BIOS" 
or as a CLI subcommand.
### More Details
See [AI_DOCUMENTATION.md](AI_DOCUMENTATION.md).
## License
[MIT-NC](LICENSE.txt).
