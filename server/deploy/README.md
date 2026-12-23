# Deploying `tonaria-server` on a Linux VPS

`tonaria-server` is a single static-friendly binary with zero config files,
zero database, and zero room keys (all cursor payloads are AEAD-sealed
end-to-end by clients).

## 2-minute setup (Ubuntu / Debian)

```bash
# 1. Create a dedicated unprivileged user
sudo useradd --system --no-create-home --shell /usr/sbin/nologin tonaria

# 2. Download the latest release binary (or copy your own build)
sudo install -m 0755 tonaria-server-linux-x64 /usr/local/bin/tonaria-server

# 3. Install and start the systemd unit
sudo install -m 0644 tonaria-server.service /etc/systemd/system/tonaria-server.service
sudo systemctl daemon-reload
sudo systemctl enable --now tonaria-server

# 4. Open UDP port 9000 in firewall (ufw example)
sudo ufw allow 9000/udp

# 5. Check status & logs (only room/peer counts are logged; zero cursor telemetry)
sudo systemctl status tonaria-server
journalctl -u tonaria-server -f
```
