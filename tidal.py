"""Compatibility entry point for existing account-linking commands."""
import os
from shutil import which

if __name__ == '__main__':
    if which('navibeat'):
        os.execlp('navibeat', 'navibeat', 'link')
    os.execlp('cargo', 'cargo', 'run', '--quiet', '--locked', '--release', '--', 'link')
