# Her voice in your microphone

`magi-voice.conf` makes two loopbacks in their own PipeWire client (no PipeWire restart):

- `magi_voice` ("MAGI VOICE"), a sink for the TTS that plays on your default output, and
- `magi_voice_mic`, a copy of it that WirePlumber leaves unlinked (`node.autoconnect = false`).

`consensus mic` (and the ears daemon) links `magi_voice_mic` into the source your call app records.
WirePlumber won't link a stream into a virtual source such as Easy Effects' `easyeffects_source` by
itself, which is why the links are kept by MAGI.

```sh
cp magi-voice.conf ~/.config/pipewire/
cp magi-voice.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now magi-voice
```

Then in `config.toml`: add `--target magi_voice` to the `pw-play` of your TTS commands and

```toml
[mic]
from = "magi_voice_mic"
into = "easyeffects_source"   # or whatever source your call app uses (pw-link -i lists the inputs)
```

`magi_voice_mic`'s volume (pavucontrol, `wpctl`) sets how loud she is in the call without changing how
loud you hear her.
