"""Dev-only paired CPU benchmark on the FLEURS ru_ru dev split."""

import csv
import io
import json
from pathlib import Path
import re
import sys
import tarfile
import time

import numpy as np
import onnxruntime as ort
import soundfile as sf
import torch
import torchaudio


def words(text):
    return re.findall(r'[^\W_]+', text.lower().replace('ё', 'е'))


def distance(reference, prediction):
    row = list(range(len(prediction) + 1))
    for i, word in enumerate(reference, 1):
        next_row = [i]
        for j, candidate in enumerate(prediction, 1):
            next_row.append(min(row[j] + 1, next_row[-1] + 1, row[j - 1] + (word != candidate)))
        row = next_row
    return row[-1]


def main(root):
    torch.set_num_threads(2)
    data = root / 'fleurs/data/ru_ru'
    with (data / 'dev.tsv').open(encoding='utf-8', newline='') as source:
        refs = {row[1]: words(row[3]) for row in csv.reader(source, delimiter='\t')}
    models = [(Path('models/v3_e2e_ctc.int8.onnx'), Path('models/v3_e2e_ctc_vocab.txt')),
              (root / 'gigaam_ctc_q.onnx', root / 'gigaam_ctc_vocab.txt')]
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = 2
    opts.inter_op_num_threads = 1
    sessions = []
    for graph, vocab_file in models:
        vocab = {}
        for line in vocab_file.read_text(encoding='utf-8').splitlines():
            token, index = line.rsplit(' ', 1)
            vocab[int(index)] = token.replace('▁', ' ')
        session = ort.InferenceSession(str(graph), opts, providers=['CPUExecutionProvider'])
        sessions.append((session, vocab))

    mel = torchaudio.transforms.MelSpectrogram(sample_rate=16000, n_fft=320, hop_length=160,
                                               n_mels=64, center=False, mel_scale='htk')
    for tensor in (mel.spectrogram.window, mel.mel_scale.fb):
        tensor.copy_(tensor.to(torch.bfloat16))
    total_words = count = 0
    audio_seconds = 0.0
    elapsed = [0.0, 0.0]
    errors = [0, 0]
    with tarfile.open(data / 'audio/dev.tar.gz', 'r|gz') as archive:
        for entry in archive:
            ref = refs.get(Path(entry.name).name)
            if not entry.isfile() or not ref:
                continue
            audio, rate = sf.read(io.BytesIO(archive.extractfile(entry).read()), dtype='float32')
            assert rate == 16000 and audio.ndim == 1
            features = mel(torch.from_numpy(audio)[None]).clamp_(1e-9, 1e9).log().numpy()
            inputs = {'features': features, 'feature_lengths': np.array([features.shape[2]], dtype=np.int64)}
            for i in (count % 2, 1 - count % 2):
                session, vocab = sessions[i]
                start = time.perf_counter()
                logits, = session.run(['log_probs'], inputs)
                elapsed[i] += time.perf_counter() - start
                assert logits.shape[-1] == len(vocab)
                previous = -1
                text = []
                for index in logits[0].argmax(axis=-1):
                    token = vocab[index]
                    if index != previous and token != '<blk>':
                        text.append(token)
                    previous = index
                errors[i] += distance(ref, words(''.join(text)))
            total_words += len(ref)
            count += 1
            audio_seconds += len(audio) / rate
    assert count > 0
    print(json.dumps(dict(clips=count, words=total_words, audio_seconds=audio_seconds, errors=errors,
                          wer=[n / total_words for n in errors], rtf=[t / audio_seconds for t in elapsed])))


if __name__ == '__main__':
    main(Path(sys.argv[1]))
