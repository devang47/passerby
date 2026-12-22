# /// script
# dependencies = ["numpy"]
# ///
"""Synthesizes the demo video's soundtrack (no samples, no licences): uv run music.py out.wav [seconds]"""
import sys
import wave

import numpy as np

SR, BEAT = 48_000, 0.5
SECONDS = int(sys.argv[2]) if len(sys.argv) > 2 else 84
SHORT = SECONDS < 84  # the square cut, which starts fast
mix = np.zeros((SR * (SECONDS + 4), 2))
rng = np.random.default_rng(1)


def add(at, sound, gain=1.0, pan=0.0):
    i = int(at * SR)
    if i >= len(mix):
        return
    sound = sound[: len(mix) - i]
    mix[i : i + len(sound), 0] += sound * gain * (1 - max(0, pan))
    mix[i : i + len(sound), 1] += sound * gain * (1 + min(0, pan))


def t(d):
    return np.arange(int(d * SR)) / SR


def hz(note):
    return 440 * 2 ** ((note - 69) / 12)


def pad(note, d):
    x, f = t(d + 1.2), hz(note)
    s = sum(np.sin(2 * np.pi * f * k * x * (1 + c) + k) / k**2 for k in (1, 2, 3) for c in (-0.0015, 0.0015))
    return s * np.clip(x / 0.9, 0, 1) * np.clip((d + 1.2 - x) / 1.2, 0, 1)


def pluck(note):
    x, f = t(1.4), hz(note)
    return (np.sin(2 * np.pi * f * x + 1.6 * np.exp(-x * 14) * np.sin(2 * np.pi * 2 * f * x))) * np.exp(-x * 5) * np.clip(x / 0.004, 0, 1)


def kick():
    x = t(0.35)
    return np.sin(2 * np.pi * (48 * x + 5 * (1 - np.exp(-x * 28)))) * np.exp(-x * 11) * np.clip(x / 0.002, 0, 1)


def hat():
    x = t(0.06)
    return np.diff(rng.standard_normal(len(x) + 1)) * np.exp(-x * 90)


def pop(note):
    x = t(0.16)
    return np.sin(2 * np.pi * hz(note) * x * (1 + 0.25 * np.exp(-x * 60))) * np.exp(-x * 28) * np.clip(x / 0.002, 0, 1)


# Four chords, 4 s each. Voices: bass, then three.
CHORDS = [(41, 60, 64, 69), (43, 59, 62, 67), (45, 60, 64, 67), (36, 59, 64, 67)]
for bar in range(SECONDS // 4):
    at, chord = bar * 4, CHORDS[bar % 4]
    for j, n in enumerate(chord):
        add(at, pad(n, 4), 0.10 if j else 0.16, (j - 1.5) * 0.3 if j else 0)
    for k in range(8):  # arpeggio
        if at + k * BEAT < SECONDS - (1.5 if SHORT else 5):
            add(at + k * BEAT, pluck(chord[1 + k * 2 % 3] + (12 if k % 4 == 3 else 0)), 0.13, 0.35 * (-1) ** k)

# The beat rests while things are explained, and returns when they get faster.
for b in range(int(SECONDS / BEAT)):
    at = b * BEAT
    if at < 18.4 if SHORT else at < 11 or 34.5 <= at < 42.5 or 47.5 <= at < 78:
        if b % 2 == 0:
            add(at, kick(), 0.5)
        add(at + BEAT / 2, hat(), 0.035, 0.3)

for at in (0.5, 2.9) if SHORT else (14, 18.7):  # messages in the chat
    add(at, pop(76), 0.2, 0.3)
add(2 if SHORT else 16.9, pop(72), 0.16, -0.2)
for at in () if SHORT else (64.2, 65.8, 67.4):  # cut off
    add(at, pop(58), 0.3)
CLICKS = ((4.4, 72), (10.1, 76), (12.6, 74), (15.3, 76), (18.7, 72))
for at, n in CLICKS if SHORT else ((4.4, 72), (12.3, 76), (34.5, 74), (50.4, 76), (79.2, 72)):  # something clicks into place
    add(at, pluck(n), 0.22, -0.3)
    add(at + 0.09, pluck(n + 7), 0.22, 0.3)

mix = mix[: SR * SECONDS]
x = np.arange(len(mix)) / SR
mix *= (np.clip(x / 0.5, 0, 1) * np.clip((SECONDS - x) / 2.5, 0, 1))[:, None]
mix = np.tanh(mix * 0.9 / np.abs(mix).max() * 1.2) * 0.8
with wave.open(sys.argv[1], "wb") as f:
    f.setnchannels(2), f.setsampwidth(2), f.setframerate(SR)
    f.writeframes((mix * 32767).astype("<i2").tobytes())
