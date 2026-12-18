from os import path
from sys import version_info
from sysconfig import get_config_var

from setuptools import Extension, find_packages, setup
from setuptools.command.build import build
from setuptools.command.build_ext import build_ext
from setuptools.command.egg_info import egg_info
from wheel.bdist_wheel import bdist_wheel

gil_disabled = get_config_var("Py_GIL_DISABLED")


class Build(build):
    def run(self):
        if path.isdir("queries"):
            dest = path.join(self.build_lib, "tree_sitter_PARSER_NAME", "queries")
            self.copy_tree("queries", dest)
        super().run()


class BuildExt(build_ext):
    def build_extension(self, ext: Extension):
        if self.compiler.compiler_type != "msvc":
            ext.extra_compile_args = ["-std=c11", "-fvisibility=hidden"]
        else:
            ext.extra_compile_args = ["/std:c11", "/utf-8"]
        if self.plat_name.startswith("linux"):
            ext.extra_link_args = ["-Wl,-z,relro,-z,now"]
        if path.exists("src/scanner.c"):
            ext.sources.append("src/scanner.c")
        if ext.py_limited_api:
            if not gil_disabled:
                ext.define_macros.append(("Py_LIMITED_API", "0x030B0000"))
            else:
                ext.define_macros.extend([
                    ("Py_LIMITED_API", "0x030F0000"),
                    ("Py_TARGET_ABI3T", "0x030F0000"),
                ])
        super().build_extension(ext)

    def get_export_symbols(self, ext):
        return [] if version_info >= (3, 15) else ["PyInit__binding"]


class BdistWheel(bdist_wheel):
    def get_tag(self):
        python, abi, platform = super().get_tag()
        if not python.startswith("cp"):
            return python, abi, platform
        if not gil_disabled:
            python, abi = "cp311", "abi3"
        elif version_info.minor >= 15:
            python, abi = "cp315", "abi3.abi3t"
        return python, abi, platform


class EggInfo(egg_info):
    def find_sources(self):
        super().find_sources()
        self.filelist.recursive_include("queries", "*.scm")
        self.filelist.include("src/tree_sitter/*.h")
        self.filelist.include("src/*.c")


setup(
    packages=find_packages("bindings/python"),
    package_dir={"": "bindings/python"},
    package_data={
        "tree_sitter_LOWER_PARSER_NAME": ["*.pyi", "py.typed"],
        "tree_sitter_LOWER_PARSER_NAME.queries": ["*.scm"],
    },
    ext_package="tree_sitter_LOWER_PARSER_NAME",
    ext_modules=[
        Extension(
            name="_binding",
            sources=[
                "bindings/python/tree_sitter_LOWER_PARSER_NAME/binding.c",
                "src/parser.c",
            ],
            define_macros=[
                ("PY_SSIZE_T_CLEAN", None),
                ("TREE_SITTER_HIDE_SYMBOLS", None),
            ],
            include_dirs=["src"],
            py_limited_api=not gil_disabled or version_info.minor >= 15,
        )
    ],
    cmdclass={
        "build": Build,
        "build_ext": BuildExt,
        "bdist_wheel": BdistWheel,
        "egg_info": EggInfo,
    },
    zip_safe=False
)
