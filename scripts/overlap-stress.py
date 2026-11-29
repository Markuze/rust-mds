#!/usr/bin/env python3
"""Run the single-rank overlap stress. See overlap_stress.py."""

from __future__ import annotations

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from overlap_stress import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
