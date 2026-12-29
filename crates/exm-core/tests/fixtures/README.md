# Synthetic media fixtures

`silence.mp3` contains 0.1 seconds of generated mono silence at 8 kHz. It contains no speech or music. The fixture checks media format validation and byte-for-byte delivery. It does not validate text-to-speech quality or playback.

The fixture was generated with FFmpeg and the LAME encoder using the following command.

```sh
ffmpeg -v error -nostdin -f lavfi -i anullsrc=r=8000:cl=mono -t 0.1 -c:a libmp3lame -map_metadata -1 -f mp3 silence.mp3
```

Tests include the resulting bytes directly and need no encoder installation or network access.
