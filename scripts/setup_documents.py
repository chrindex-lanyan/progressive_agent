"""Install optional document support on the Linux host running Progressive Agent."""

import argparse
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys


PDF_PACKAGES = ["bubblewrap", "python3-gi", "python3-gi-cairo", "gir1.2-poppler-0.18", "fonts-dejavu-core"]
OFFICE_PACKAGES = ["libreoffice-writer", "libreoffice-calc", "libreoffice-impress"]


def system_install(packages: list[str]) -> list[str]:
    if not shutil.which("apt-get"):
        raise ValueError("请用本发行版的包管理器安装对应组件：" + " ".join(packages))
    prefix = [] if os.geteuid() == 0 else ["sudo"]
    if prefix and not shutil.which("sudo"):
        raise ValueError("请让主机管理员执行：apt-get install " + " ".join(packages))
    return [*prefix, "apt-get", "install", "--no-install-recommends", "--no-remove", "-y", *packages]


def main() -> int:
    parser = argparse.ArgumentParser(description="为 Linux 上的预览插件或模型文档工具按需安装依赖。")
    parser.add_argument("feature", choices=["pdf", "office", "tools"],
                        help="pdf 或 office 用于单页预览，tools 用于模型读取和编辑文档")
    feature = parser.parse_args().feature
    if sys.platform != "linux":
        print("请在运行相应插件的 Linux 主机上执行。用本设备的默认应用打开文档无需安装。")
        return 1

    commands: list[list[str]] = []
    try:
        if feature == "tools":
            python = "/usr/bin/python3"
            venv = Path.home() / ".local/share/progressive-agent/document-tools"
            requirements = Path(__file__).resolve().parents[1] / "plugins/python-documents/requirements.txt"
            if not requirements.is_file():
                raise ValueError(f"未找到包内文档依赖清单 {requirements}")
            print(f"为当前账号安装文档解析和编辑库。虚拟环境位于 {venv}")
            new_venv = not (venv / "bin/python").is_file()
            prerequisites = []
            if not Path("/usr/bin/bwrap").is_file():
                prerequisites.append("bubblewrap")
            if new_venv and subprocess.run([python, "-c", "import ensurepip"], capture_output=True).returncode:
                prerequisites.append("python3-venv")
            if prerequisites:
                commands.append(system_install(prerequisites))
            if new_venv:
                commands.append([python, "-m", "venv", str(venv)])
            commands.append([str(venv / "bin/python"), "-m", "pip", "install", "--only-binary=:all:",
                             "-r", str(requirements)])
        else:
            packages = PDF_PACKAGES + (OFFICE_PACKAGES if feature == "office" else [])
            print("将使用主机包管理器安装内置页面预览组件。系统应用打开原件无需这些组件。")
            commands.append(system_install(packages))

        for command in commands:
            print("  " + shlex.join(command))
        answer = input("现在执行上述安装？[y/N] ").strip().lower()
        if answer not in {"y", "yes", "是"}:
            print("已取消。")
            return 0
        for command in commands:
            subprocess.run(command, check=True)
    except EOFError:
        print("未确认，已取消。")
        return 0
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(str(error), file=sys.stderr)
        return 1
    print("安装命令已完成。请重启工作台，再从 WebUI 打开一份文档。")
    if feature == "office":
        print("Office 页面预览需要兼容的 LibreOffice。自备安装可设置 PA_OFFICE_PREVIEW_HOME；受管 WebUI 还需在 [ingress].env_allowlist 中加入同名变量。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
