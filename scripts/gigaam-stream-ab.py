"""Compare the Aquilum RU draft, GigaAM streaming and CTC on FLEURS dev."""

import argparse
import csv
import io
import json
from pathlib import Path
import runpy
import sys
import tarfile
import time

import numpy as np
import onnxruntime as ort
import sherpa_onnx
import soundfile as sf
import torch

scripts = Path(__file__).parent
stream = runpy.run_path(str(scripts / 'gigaam-stream-smoke.py'))
scoring = runpy.run_path(str(scripts / 'gigaam-ctc-ab.py'))


def main(root, drafts):
    model = stream['load'](root / 'stream')
    zip_dir = root / 'zip'
    zipformer = sherpa_onnx.OnlineRecognizer.from_transducer(
        tokens=str(zip_dir / 'tokens.txt'), encoder=str(zip_dir / 'encoder.int8.onnx'),
        decoder=str(zip_dir / 'decoder.onnx'), joiner=str(zip_dir / 'joiner.int8.onnx'),
        num_threads=2, sample_rate=16000, feature_dim=80, enable_endpoint_detection=False,
    )
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = 2
    opts.inter_op_num_threads = 1
    ctc = ort.InferenceSession(str(root / 'gigaam_ctc_q.onnx'), opts, providers=['CPUExecutionProvider'])
    vocab = {int(i): t.replace('▁', ' ') for t, i in (
        line.rsplit(' ', 1) for line in (root / 'gigaam_ctc_vocab.txt').read_text(encoding='utf-8').splitlines()
    )}
    data = root / 'fleurs/data/ru_ru'
    words, distance = scoring['words'], scoring['distance']
    with (data / 'dev.tsv').open(encoding='utf-8', newline='') as source:
        refs = {row[1]: words(row[3]) for row in csv.reader(source, delimiter='\t')}

    def zip_decode(audio, observe=None):
        track = zipformer.create_stream()
        first = None
        for offset in range(0, len(audio), 5120):
            packet = audio[offset:offset + 5120]
            track.accept_waveform(16000, packet)
            while zipformer.is_ready(track):
                zipformer.decode_stream(track)
            text = zipformer.get_result(track)
            if observe is not None:
                observe(offset + len(packet), text)
            if first is None and text:
                first = (offset + len(packet)) / 16
        track.accept_waveform(16000, np.zeros(4800, dtype=np.float32))
        track.input_finished()
        while zipformer.is_ready(track):
            zipformer.decode_stream(track)
        return zipformer.get_result(track), first

    def ctc_decode(audio, observe=None):
        mel = model[-1](torch.from_numpy(audio)[None]).clamp_(1e-9, 1e9).log().numpy()
        logits, = ctc.run(['log_probs'], {'features': mel, 'feature_lengths': np.array([mel.shape[2]], dtype=np.int64)})
        indices = logits[0].argmax(axis=-1)
        return ''.join(vocab[t] for i, t in enumerate(indices) if vocab[t] != '<blk>' and (i == 0 or t != indices[i-1])), None

    def rnnt_decode(audio, observe=None):
        result = stream['decode'](model, audio, 320, observe)
        return result['text'], result['first_token_audio_ms']

    decoders = [zip_decode, rnnt_decode] if drafts else [zip_decode, rnnt_decode, ctc_decode]
    checkpoints = {second: [[0, 0, 0, 0] for _ in range(2)] for second in (2, 4, 6, 8)}
    elapsed, errors, first = [0.0]*3, [0]*3, [[], [], []]
    clips = total_words = seconds = 0
    with tarfile.open(data / 'audio/dev.tar.gz', 'r|gz') as archive:
        for entry in archive:
            ref = refs.get(Path(entry.name).name)
            if not entry.isfile() or not ref:
                continue
            audio, rate = sf.read(io.BytesIO(archive.extractfile(entry).read()), dtype='float32')
            assert rate == 16000 and audio.ndim == 1
            for i in [(clips+j) % len(decoders) for j in range(len(decoders))]:
                snapshots = []
                start = time.perf_counter()
                text, latency = decoders[i](audio, (lambda end, text: snapshots.append((end, text))) if drafts else None)
                elapsed[i] += time.perf_counter() - start
                if drafts:
                    for second, totals in checkpoints.items():
                        if second * rate >= len(audio):
                            continue
                        snapshot = next((text for end, text in reversed(snapshots) if end <= second * rate), '')
                        draft = words(snapshot)
                        # Do not charge unsaid reference suffixes as deletions.
                        prefix_errors = min(distance(ref[:n], draft) for n in range(len(ref) + 1))
                        leading_correct = next((n for n, (a, b) in enumerate(zip(ref, draft)) if a != b), min(len(ref), len(draft)))
                        for k, value in enumerate((1, len(draft), prefix_errors, leading_correct)):
                            totals[i][k] += value
                errors[i] += distance(ref, words(text))
                if latency is not None and latency < len(audio) / 16:
                    first[i].append(latency)
            clips += 1
            total_words += len(ref)
            seconds += len(audio) / rate
    assert clips > 0
    if drafts:
        print(json.dumps(dict(models=['zipformer', 'stream_rnnt'], columns=['clips', 'displayed_words', 'prefix_edits', 'consecutive_correct_initial_words'], checkpoints=checkpoints)))
        return
    print(json.dumps(dict(clips=clips, words=total_words, audio_seconds=seconds,
                         models=['zipformer', 'stream_rnnt', 'ctc'], errors=errors,
                         wer=[e/total_words for e in errors], rtf=[t/seconds for t in elapsed],
                         pre_eof_counts=[len(x) for x in first[:2]],
                         first_nonempty_audio_ms_p50=[float(np.median(x)) if x else None for x in first[:2]])))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    parser.add_argument('--drafts', action='store_true')
    args = parser.parse_args()
    main(args.root, args.drafts)
