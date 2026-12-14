#!/usr/bin/env python3
"""Serve a local E5 embedding model for the optional Fox passage reranker."""
import argparse
from collections import OrderedDict
import hashlib
import json
import os
from pathlib import Path
import socket
import stat

os.environ["HF_HUB_OFFLINE"] = "1"
os.environ["TOKENIZERS_PARALLELISM"] = "false"


def cached_encoder(embed, capacity=512):
    """Reuse unchanged embeddings without retaining prompts or source text."""
    vectors = OrderedDict()

    def encode(texts):
        keys = [hashlib.sha256(text.encode()).digest() for text in texts]
        missing = {}
        for key, text in zip(keys, texts):
            if key in vectors:
                vectors.move_to_end(key)
            else:
                missing[key] = text
        if missing:
            vectors.update(zip(missing, embed(list(missing.values())), strict=True))
        result = [vectors[key] for key in keys]
        while len(vectors) > capacity:
            vectors.popitem(last=False)
        return result

    return encode


def encoder(directory, threads):
    import torch
    from transformers import AutoModel, AutoTokenizer

    torch.set_num_threads(threads)
    tokenizer = AutoTokenizer.from_pretrained(directory, local_files_only=True, trust_remote_code=False)
    model = AutoModel.from_pretrained(
        directory, local_files_only=True, trust_remote_code=False, use_safetensors=True
    ).eval()

    @torch.inference_mode()
    def embed(batch):
        inputs = tokenizer(batch, padding=True, truncation=True, max_length=128, return_tensors="pt")
        hidden = model(**inputs).last_hidden_state
        masked = hidden * inputs["attention_mask"].unsqueeze(-1)
        vectors = torch.nn.functional.normalize(masked.sum(1), dim=1)
        return [row.clone() for row in vectors]

    encode = cached_encoder(embed)

    @torch.inference_mode()
    def score(query, passages):
        vectors = torch.stack(encode(["query: " + query, *("passage: " + text for text in passages)]))
        return (vectors[1:] @ vectors[0]).clamp(-1, 1).tolist()

    score("warmup", ["one", "two"])
    return score


def serve(path, score):
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as server:
        server.bind(str(path))
        try:
            print(f"Listening on {path}", flush=True)
            while True:
                msg, peer = server.recvfrom(32768)
                if not peer or len(msg) == 32768:
                    continue
                try:
                    req = json.loads(msg)
                    query, passages = req["query"], req["passages"]
                    if not (isinstance(query, str) and len(query) <= 512
                            and isinstance(passages, list) and 2 <= len(passages) <= 8
                            and all(isinstance(p, str) and len(p) <= 512 for p in passages)):
                        continue
                    reply = json.dumps(score(query, passages), allow_nan=False).encode()
                    server.sendto(reply, socket.MSG_DONTWAIT, peer)
                except (KeyError, TypeError, ValueError, OSError, RecursionError):
                    continue
        finally:
            path.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", type=Path, help="local E5 directory with safetensors weights")
    parser.add_argument("socket", type=Path, help="absolute path in a private directory")
    parser.add_argument("--threads", type=int, choices=range(1, 17), default=4)
    args = parser.parse_args()
    if not args.model.is_dir() or not args.socket.is_absolute():
        parser.error("supply a local model directory and an absolute socket path")
    os.umask(0o077)
    args.socket.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    directory = args.socket.parent.lstat()
    if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.geteuid() or directory.st_mode & 0o077:
        parser.error("use a private directory owned by your user (mode 0700)")
    try:
        serve(args.socket, encoder(args.model, args.threads))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
