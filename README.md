# yaJarvis Station Voice — родной голос Алисы

Плагин озвучки для [YaJarvis](https://github.com/newfpv/YaJarvis): синтез речи через тот же
облачный `uniproxy` Яндекса, которым говорит штатная Алиса. Без ключей, без подписок и без
отдельного сервера.

## Что это

- TTS-плагин `station-voice` с 13 голосами станции. По умолчанию — **Алиса** (`shitova.us`).
- Голоса: `shitova.us` (Алиса), `zahar` (Захар), `ermil`, `kolya`, `kostya`, `valtz`,
  `oksana`, `jane`, `omazh`, `alyss`, `nastya`, `sasha`, `good_oksana`.
- PCM 24 кГц, длинный текст режется на части; работает в классическом конвейере YaJarvis.
- Никаких API-ключей и лимитов ElevenLabs/Fish Audio.

## Установка

1. Скачайте нужный ZIP из раздела Releases:
   - `jarvis-plugin-arm64.zip` — для 64-битных Станций (включая Лайт 1 на aarch64);
   - `jarvis-plugin-armv7.zip` — для 32-битных.
2. Панель YaJarvis → **Подключения → Плагины → Установить .zip**.
3. В профиле ассистента выберите:
   - TTS-движок: `station-voice`;
   - голос: «Алиса» или любой другой из списка.

## Как это работает

1. Ядро вызывает `tts.speak` с текстом и голосом.
2. Плагин отправляет `TTS.Generate` в `wss://uniproxy.alice.yandex.net/uni.ws`.
3. Сервер возвращает PCM s16le 24 кГц; плагин отдаёт его ядру как обычный TTS-провайдер.

Протокол и список голосов основаны на [PR #139](https://github.com/newfpv/YaJarvis/pull/139)
Xandir150. Спасибо ему за исследование.

## Важно

- Это **неофициальный** плагин, не связан с Яндексом и не является частью YaJarvis.
- Используется недокументированный анонимный endpoint `uniproxy`; Яндекс может его изменить
  или закрыть. Владелец YaJarvis по этой же причине не стал брать PR #139 в ядро.
- Плагин передаёт текст озвучки в Яндексу; других данных не собирает.
- Риск использования — на вас. Good luck, бро.

## Сборка

Установите Go 1.22+ и выполните:

```bash
# arm64
CGO_ENABLED=0 GOOS=linux GOARCH=arm64 go build -trimpath -ldflags="-s -w" -o station-voice .
# armv7
CGO_ENABLED=0 GOOS=linux GOARCH=arm GOARM=7 go build -trimpath -ldflags="-s -w" -o station-voice .
```

Для каждой архитектуры положите рядом `plugin.json` с соответствующим `"arch"` и упакуйте в ZIP.
Релизный workflow делает это автоматически по тегу `v*`.

## Почему Go

Плагин реализует протокол плагинов YaJarvis (stdio: 4-байтная длина кадра + JSON, `api: 1`)
на Go и помечен в манифесте как `kind: rust`, потому что ядро запускает нативные плагины
именно так. Rust SDK / Docker / crate-сборка не требуются. Если автор захочет, логику легко
перенести на официальный Rust SDK.

## Лицензия

MIT. Смотри [LICENSE](LICENSE).

## Станции на Android

Для Яндекс Станции 1 на Android нужен отдельный пакет `jarvis-plugin-android-arm64.zip`: программа для Linux-станций на Android не подходит. Пакет собирается из готового `jarvis-plugin-arm64.zip`, нужен Android NDK r25 или новее:

```sh
sh scripts/android.sh путь/к/jarvis-plugin-arm64.zip
```

Релизный workflow добавляет этот пакет в релиз сам.
