# Brand & Icon Lore — Tonaria

Canonical visual identity and icon specification for **Tonaria** (from Japanese
*tonari* — "neighbor"; quiet presence at the desk next door, *"Stay quiet, be
loud"*).

## Files

- `assets/brand/icon-reference.jpg` — original creator mockup / reference.
- `assets/brand/tonaria-icon.svg` — canonical pure-vector master icon (used for
  32, 48, 64, 256, and 512 px exports).
- `assets/brand/tonaria-icon-small.svg` — simplified pure-vector tray icon
  without the three top outlined cursors (used for 16 and 24 px sizes).
- `assets/brand/tonaria-icon-512.png`, `assets/brand/tonaria-icon-256.png` —
  pre-rendered PNG exports for GitHub, README, and release assets.
- `client/assets/tonaria.ico` — multi-resolution Windows `.ico` (16, 24 from
  `tonaria-icon-small.svg`; 32, 48, 64, 256 from `tonaria-icon.svg`).
- `client/assets/tray-32.rgba` — pre-rendered 32x32 RGBA bytes for the system
  tray icon.

## Visual Lore (Russian original)

- **Стиль:** настроение и многослойность аппликации, но в чистом векторном
  исполнении — гладкие сплошные заливки, идеально ровные грани и лёгкие
  аккуратные тени между слоями, без фактуры бумаги, зерна, шума, неона и
  свечения.
- **Два слоя фона и волна:** снизу всегда чистый белый слой (базовое полотно,
  `#FFFFFF`), сверху — насыщенный акцентный цвет темы (по умолчанию
  фиолетово-ирисовый, `#5E4B9E`). Плавная волна между ними, поднимающаяся
  слева направо, символизирует слияние пространств и «жидкую мембрану» на
  границе экранов.
- **Два главных курсора (бирюзовый `#19B5CC` слева и кораллово-оранжевый
  `#F26D3D` справа):** два соседа рядом. Они скользят почти параллельно вверх
  и вправо вдоль гребня волны с едва заметным поворотом друг к другу — это
  ощущение компании и диалога, а не дуэль и не столкновение. Холодный
  бирюзовый служит спокойным входом для взгляда слева, тёплый коралловый даёт
  акцент справа.
- **Три контурных курсора сверху (без заливки):** остальные друзья и живое
  пространство вокруг — они повёрнуты вразнобой и даны только тонкой светлой
  окантовкой, чтобы создавать лёгкое ощущение потока и не спорить с главной
  парой.

## Icon Packaging Rules

- Crop strictly to the rounded-square silhouette with transparent corners;
  never include the dark presentation backdrop or paper grain from the
  reference mockup.
- Keep the full composition for large sizes (32, 48, 64, 256 px).
- For small tray sizes (16, 24 px), omit the three outlined cursors on top,
  keeping only the wave and the two large cursor silhouettes.

## Brand & Trademark Protection

The **Tonaria** name, logo, and canonical icon assets in `assets/brand/` and
`client/assets/` are **not** granted for free rebranding alongside the source
code license (`LICENSE`). Forks or derivative distributions must replace the
name and icon unless expressly authorized by `SolarStub (potato2236)`.
