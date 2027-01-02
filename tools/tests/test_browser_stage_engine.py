"""Check native Browser requirements without a Ladybird build or a desktop."""

import hashlib
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


class NativeBuildTest(unittest.TestCase):
    def test_chromium_restores_the_stamp_only_for_the_bundled_clang(self):
        builder = Path(__file__).resolve().parents[1] / "browser/build-chromium-sdk"
        unpack = runpy.run_path(builder)["unpack_chromium"]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "chromium"
            relative = Path("third_party/llvm-build/Release+Asserts")
            llvm = source / relative
            (llvm / "bin").mkdir(parents=True)
            clang = llvm / "bin/clang"
            clang.write_bytes(b"bundled compiler")
            clang.chmod(0o755)
            stamp = llvm / "cr_build_revision"
            version = b"llvmorg-24-test-1\n"
            bundle = llvm / ".Linux_x64_clang-llvmorg-24-test-1.tar.xz"
            def package(revision):
                stamp.write_bytes(revision)
                with tarfile.open(bundle, "w:xz") as packed:
                    packed.add(clang, "bin/clang")
                    packed.add(stamp, stamp.name)
                digest = hashlib.sha256(bundle.read_bytes()).hexdigest()
                (source / "DEPS").write_text("'object_name': 'Linux_x64/clang-llvmorg-24-test-1.tar.xz',\n"
                                             f"'sha256sum': '{digest}',\n")
                stamp.unlink()

            def install(case, *, refused=False):
                archive = root / "src.tar.xz"
                with tarfile.open(archive, "w:xz") as packed:
                    packed.add(source, "chromium")
                if refused:
                    with self.assertRaises(SystemExit):
                        unpack(archive, root / case)
                else:
                    unpack(archive, root / case)
                return (root / case / relative / stamp.name).read_bytes()

            package(version)
            self.assertEqual(install("missing"), version)
            stamp.write_bytes(b"\n")
            self.assertEqual(install("blank"), version)
            stamp.write_bytes(b"manual\n")
            self.assertEqual(install("manual"), b"manual\n")
            stamp.write_bytes(b"\n")
            clang.write_bytes(b"another compiler")
            self.assertEqual(install("different", refused=True), b"\n")
            clang.write_bytes(b"bundled compiler")
            with bundle.open("ab") as f:
                f.write(b"changed")
            self.assertEqual(install("unverified", refused=True), b"\n")
            package(b"another revision\n")
            stamp.write_bytes(b"\n")
            self.assertEqual(install("wrong-revision", refused=True), b"\n")

    def test_native_builder_needs_the_linker_library_and_the_shader_compiler(self):
        builder = Path(__file__).resolve().parents[1] / "browser/build-engine"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = dict(os.environ, PKG_CONFIG_PATH="", PKG_CONFIG_LIBDIR=directory)
            (root / "vulkan").mkdir()
            (root / "vulkan/vulkan.h").touch()
            (root / "libvulkan.so.1").touch()
            for module in ("vulkan", "libdrm", "libva", "libva-drm"):
                (root / f"{module}.pc").write_text(f"includedir={root}\nlibdir={root}\nName: {module}\nDescription: test\nVersion: 1.8\n")
            for name in ("bash", "dirname"):
                (root / name).symlink_to(shutil.which(name))
            (root / "pkg-config").symlink_to(shutil.which("pkgconf") or shutil.which("pkg-config"))
            env["PATH"] = directory

            def check():
                return subprocess.run([builder, "--check-deps"], env=env, capture_output=True, text=True, timeout=10)

            incomplete = check()
            self.assertNotEqual(incomplete.returncode, 0)
            self.assertIn("vulkan-loader-devel", incomplete.stderr)
            self.assertIn("glslangValidator", incomplete.stderr)
            (root / "glslangValidator").symlink_to(root / "bash")
            (root / "libvulkan.so").symlink_to(root / "libvulkan.so.1")
            complete = check()
            self.assertEqual(complete.returncode, 0, complete.stderr)

    def test_every_engine_requires_dma_buf_even_when_vaapi_was_requested(self):
        stage = Path(__file__).resolve().parents[1] / "browser/stage-engine"
        with tempfile.TemporaryDirectory() as directory:
            build = Path(directory) / "Build/olo"
            build.mkdir(parents=True)
            cache = build / "CMakeCache.txt"

            def check(*options):
                return subprocess.run([sys.executable, stage, "--check-native", *options, build],
                                      capture_output=True, text=True, timeout=10)

            for vulkan, buffers, missing in (("OFF", "OFF", "HAS_VULKAN"), ("ON", "OFF", "USE_VULKAN_DMABUF_IMAGES"),
                                             ("ON", None, "USE_VULKAN_DMABUF_IMAGES"), ("ON", "ON", None)):
                text = f"ENABLE_VAAPI:BOOL=ON\nHAS_VULKAN:BOOL={vulkan}\n"
                if buffers:
                    text += f"USE_VULKAN_DMABUF_IMAGES:BOOL={buffers}\n"
                cache.write_text(text)
                for options in ([], ["--develop"]):
                    result = check(*options)
                    if missing:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn(missing, result.stderr)
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr)

            # A direct staging command checks the configured engine before signing.
            cache.write_text("HAS_VULKAN:BOOL=OFF\nUSE_VULKAN_DMABUF_IMAGES:BOOL=OFF\n"
                             "Vulkan_LIBRARY:FILEPATH=Vulkan_LIBRARY-NOTFOUND\nGLSLANG_VALIDATOR:FILEPATH=GLSLANG_VALIDATOR-NOTFOUND\n")
            dest = Path(directory) / "set"
            for options in ([], ["--develop"]):
                result = subprocess.run([sys.executable, stage, *options, dest], capture_output=True, text=True, timeout=10,
                                        env=dict(os.environ, OLO_LADYBIRD_SRC=directory))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("vulkan-loader-devel", result.stderr)
                self.assertIn("glslangValidator", result.stderr)
                self.assertFalse(dest.exists())


if __name__ == "__main__":
    unittest.main()
