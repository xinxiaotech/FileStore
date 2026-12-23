"""FileStore 外部驱动的例子：把 object 存成一个目录里的文件。

标准输入上是请求，标准输出上是回答：一行 JSON，后面跟着 body 那么多个字节。
标准输出只能写协议消息，要打印别的写到标准错误，会进 FileStore 的日志。
"""

import concurrent.futures
import json
import os
import shutil
import sys
import threading
import uuid

if os.name == "posix":
    import fcntl
else:
    import msvcrt


TEMPORARY = "example-dir."  # 临时文件名的开头，清理时认得出是自己的


class Refuse(Exception):
    """回答一个错误：类别，和给用户看的原因。"""

    def __init__(self, kind, message=""):
        self.kind, self.message = kind, message


def sync_dir(path):
    if os.name == "posix":  # Windows 不能对目录落盘
        fd = os.open(path, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


def present():
    """身份标记还在，才能说“没有这个 object”，才能往里写：盘拔了、没有挂载时整个目录都不见了，或者
    只剩一个空的挂载点。"""
    if marker() is None:
        raise Refuse("unavailable", "目录里没有身份标记，可能没有挂载")


def make_dir(path, top=None):
    """建目录和 top 以下的上级；新建的目录名也要落盘，否则断电后里面的文件跟着不见。"""
    if path == top or os.path.isdir(path):
        return
    make_dir(os.path.dirname(path), top)
    try:
        os.mkdir(path)
    except FileExistsError:
        pass
    sync_dir(os.path.dirname(path))


def create(path, write):
    """只创建、不覆盖，成功返回时已经落盘；别人看不到写了一半的。根目录不见了时不重新建一个。"""
    tmp = os.path.join(root, "incoming", TEMPORARY + uuid.uuid4().hex)
    make_dir(os.path.dirname(path), top=root)
    make_dir(os.path.dirname(tmp), top=root)
    try:
        with open(tmp, "xb") as f:
            write(f)
            f.flush()
            os.fsync(f.fileno())
        os.link(tmp, path)  # 目标已经有了时失败，不会覆盖
    except FileExistsError:
        raise Refuse("already-exists")
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)
    sync_dir(os.path.dirname(path))


def object_path(request):
    name = request["object"]
    return os.path.join(root, "object", name[:2], name)


def snapshot_path(request):
    return os.path.join(root, "metadata", request["name"])


def marker():
    try:
        with open(os.path.join(root, ".location")) as f:
            return f.read().strip()
    except FileNotFoundError:
        return None


def copy_from(path):
    def write(f):
        with open(path, "rb") as src:
            shutil.copyfileobj(src, f)

    return write


def made_root(location):
    """这个文件在，说明根目录是新建这个存储位置时建的。放在系统给的工作目录里：撤销新建的可能是下一个进程。"""
    return os.path.join(state_dir, location + ".made-root")


def remove_empty(*parts):
    try:
        os.rmdir(os.path.join(root, *parts))  # 只删得掉空的
    except OSError:
        pass


held = None


def lock():
    """占住这个目录，不让这台机器上另一个进程同时用。进程没了系统会放开。"""
    global held
    if held is None:
        f = open(os.path.join(root, ".lock"), "w")
        try:
            if os.name == "posix":
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            else:
                msvcrt.locking(f.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError:
            f.close()
            raise Refuse("busy")
        held = f


def unlock():
    global held
    if held is not None:
        held.close()
        held = None


# 每个操作一个函数：收到请求和内容，返回回答里的字段和内容（没有内容是 None）。


def op_open(request, body):
    global root, state_dir
    root = os.path.abspath(request["settings"]["path"])
    state_dir = request["state_dir"]
    return {"protocol": 1, "snapshots": True}, None


def op_identity(request, body):
    return {"location": marker()}, None


def op_init(request, body):
    if not os.path.isdir(root):
        make_dir(os.path.dirname(root))
        open(made_root(request["location"]), "w").close()  # 先记下再建
        os.mkdir(root)
        sync_dir(os.path.dirname(root))
    create(os.path.join(root, ".location"), lambda f: f.write(request["location"].encode()))
    lock()
    return {}, None


def op_claim(request, body):
    if marker() != request["location"]:
        raise Refuse("identity-mismatch")
    lock()  # 占住之后才能清理：别的进程可能正在用
    # 只删自己起的名字：目录成为存储位置之前，里面可能就有别人的文件。
    incoming = os.path.join(root, "incoming")
    for name in os.listdir(incoming) if os.path.isdir(incoming) else []:
        if name.startswith(TEMPORARY):
            os.unlink(os.path.join(incoming, name))
    return {}, None


def op_put(request, body):
    present()
    create(object_path(request), lambda f: f.write(body))
    return {}, None


def op_get(request, body):
    with open(object_path(request), "rb") as f:
        return {}, f.read()


def op_delete(request, body):
    os.unlink(object_path(request))
    return {}, None


def op_stat(request, body):
    usage = shutil.disk_usage(root)
    return {"total": usage.total, "free": usage.free}, None


def op_snapshot_put(request, body):
    present()
    create(snapshot_path(request), copy_from(request["file"]))
    return {}, None


def op_snapshot_get(request, body):
    shutil.copyfile(snapshot_path(request), request["file"])
    return {}, None


def op_snapshot_list(request, body):
    try:
        return {"names": os.listdir(os.path.join(root, "metadata"))}, None
    except FileNotFoundError:
        return {"names": []}, None


def op_snapshot_delete(request, body):
    os.unlink(snapshot_path(request))
    return {}, None


def op_uninit(request, body):
    if marker() != request["location"]:
        raise Refuse("identity-mismatch")
    unlock()
    for name in (".location", ".lock"):
        if os.path.exists(os.path.join(root, name)):
            os.unlink(os.path.join(root, name))
    # 只删这个驱动建的：别的空目录是用户的，根目录也是，除非是新建时建的。
    for n in range(256):
        remove_empty("object", f"{n:02x}")
    for name in ("object", "metadata", "incoming"):
        remove_empty(name)
    if os.path.exists(made_root(request["location"])):
        remove_empty()
        os.unlink(made_root(request["location"]))
    return {}, None


def op_close(request, body):
    return {}, None


OPS = {name[3:].replace("_", "-"): f for name, f in list(globals().items()) if name.startswith("op_")}
output = threading.Lock()


def answer(request, body):
    content = None
    try:
        op = OPS.get(request["op"])
        if op is None:
            raise Refuse("unsupported")
        try:
            fields, content = op(request, body)
        except FileNotFoundError:
            present()
            raise Refuse("not-found")
        reply = {"ok": True, **fields}
    except Refuse as e:
        reply = {"error": e.kind, "message": e.message}
    except PermissionError as e:
        reply = {"error": "needs-attention", "message": str(e)}
    except OSError as e:
        full = e.errno in (28, 122)  # ENOSPC、EDQUOT
        reply = {"error": "no-space" if full else "transient", "message": str(e)}
    reply["id"] = request["id"]
    if content is not None:
        reply["body"] = len(content)
    with output:
        sys.stdout.buffer.write(json.dumps(reply).encode() + b"\n" + (content or b""))
        sys.stdout.buffer.flush()


def main():
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        # 读到结尾：FileStore 不在了，退出。
        while line := sys.stdin.buffer.readline():
            request = json.loads(line)
            body = sys.stdin.buffer.read(request.get("body", 0))
            if request["op"] in ("open", "close"):
                answer(request, body)
            else:
                pool.submit(answer, request, body)
            if request["op"] == "close":
                return


if __name__ == "__main__":
    main()
