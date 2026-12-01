Flip V2 bundled Tesseract runtime

Included runtime files from the supplied Tesseract-OCR package:
- tesseract.exe
- runtime DLL files
- tessdata/eng.traineddata (English language model)

Do not remove DLLs without dependency testing. Runtime is bundled into Tauri resources via tauri.conf.json.
The application code first attempts the bundled executable, then falls back to a system PATH installation.

The upstream Tesseract license and package documentation should be retained in the project's distribution/legal materials.
