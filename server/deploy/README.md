# Deploying `tonaria-server` on a Linux VPS

`tonaria-server` is a single static-friendly binary with zero config files,
zero database, and zero room keys (all cursor payloads are AEAD-sealed
end-to-end by clients).

## 1. Initial setup (Stable on UDP 9000)

```bash
# 1. Create a dedicated unprivileged user
sudo useradd --system --no-create-home --shell /usr/sbin/nologin tonaria

# 2. Download the latest release binary (or copy your own build)
sudo install -m 0755 tonaria-server-linux-x64 /usr/local/bin/tonaria-server

# 3. Install and start the systemd unit
sudo install -m 0644 tonaria-server.service /etc/systemd/system/tonaria-server.service
sudo systemctl daemon-reload
sudo systemctl enable --now tonaria-server

# 4. Check status & logs (only room/peer counts are logged; zero cursor telemetry)
sudo systemctl status tonaria-server
journalctl -u tonaria-server -f
```

## 2. Optional Beta channel (UDP 9001)

Run an isolated beta relay alongside stable on UDP 9001 using the same
`tonaria` system user:

```bash
sudo install -m 0755 tonaria-server-linux-x64 /usr/local/bin/tonaria-server-beta
sudo install -m 0644 tonaria-server-beta.service /etc/systemd/system/tonaria-server-beta.service
sudo systemctl daemon-reload
sudo systemctl enable --now tonaria-server-beta
```

Make sure UDP 9001 is allowed in your cloud provider's firewall / security group
if one is configured.

## 3. One-time automatic deploy setup (GitHub Actions -> VPS)

`tonaria-deploy.sh` updates either `stable` (`tonaria-server` on UDP 9000) or
`beta` (`tonaria-server-beta` on UDP 9001) with SHA-256 verification and
automatic rollback, without touching firewall rules, Docker, or VPN interfaces.

### On the VPS (run once as root)

```bash
# 1. Install the deploy script (root-owned, not writable by deploy user)
sudo install -m 0755 -o root -g root tonaria-deploy.sh /usr/local/sbin/tonaria-deploy.sh

# 2. Create a dedicated deploy user with no password
sudo useradd --create-home --shell /bin/bash tonaria-deploy
sudo passwd -l tonaria-deploy

# 3. Allow tonaria-deploy to run ONLY tonaria-deploy.sh via sudo (preserving SSH_ORIGINAL_COMMAND)
sudo tee /etc/sudoers.d/tonaria-deploy >/dev/null <<'EOF'
Defaults:tonaria-deploy env_keep += "SSH_ORIGINAL_COMMAND"
tonaria-deploy ALL=(root) NOPASSWD: /usr/local/sbin/tonaria-deploy.sh
EOF
sudo chmod 0440 /etc/sudoers.d/tonaria-deploy
sudo visudo -cf /etc/sudoers.d/tonaria-deploy

# 4. Add the restricted SSH public key (replace <PUBLIC_KEY> with your ed25519 pubkey)
sudo install -d -m 0700 -o tonaria-deploy -g tonaria-deploy /home/tonaria-deploy/.ssh
sudo tee /home/tonaria-deploy/.ssh/authorized_keys >/dev/null <<'EOF'
restrict,command="sudo -n /usr/local/sbin/tonaria-deploy.sh" <PUBLIC_KEY>
EOF
sudo chown tonaria-deploy:tonaria-deploy /home/tonaria-deploy/.ssh/authorized_keys
sudo chmod 0600 /home/tonaria-deploy/.ssh/authorized_keys
```

### Generate the dedicated deploy keypair (on your workstation)

```bash
ssh-keygen -t ed25519 -N "" -C "tonaria-github-deploy" -f tonaria-deploy-key
```

Put `tonaria-deploy-key.pub` into `/home/tonaria-deploy/.ssh/authorized_keys`
above, then configure these GitHub Actions repository secrets (in your private
development repo where `.github/workflows/release.yml` runs):

- `VPS_HOST` — VPS IP or DNS name (e.g. `tonaria.fluffyboy.online`)
- `VPS_SSH_KEY` — full contents of the private key `tonaria-deploy-key`
- `VPS_HOST_KEY` *(recommended)* — output of `ssh-keyscan -t ed25519 <VPS_HOST>`
- `VPS_PORT` *(optional)* — SSH port if not `22`
- `VPS_USER` *(optional)* — defaults to `tonaria-deploy`

After setting these secrets, delete the local `tonaria-deploy-key` private key
file if you only deploy via GitHub Actions. Pushing `v0.x.y` will automatically
deploy to `stable` (UDP 9000); pushing `v0.x.y-beta.z` will automatically deploy
to `beta` (UDP 9001).
