"""Compatibility entry point for existing proxy installations."""
import os
from shutil import which

if __name__ == '__main__':
    if which('navibeat'):
        os.execlp('navibeat', 'navibeat')
    os.execlp('cargo', 'cargo', 'run', '--quiet', '--locked', '--release')
