"""PyInstaller entrypoint for PhoneCam.exe."""

import multiprocessing
from phonecam.app import main

if __name__ == "__main__":
    multiprocessing.freeze_support()
    main()
