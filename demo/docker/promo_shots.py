import sys, time
from selenium import webdriver
from selenium.webdriver.common.actions.action_builder import ActionBuilder
from selenium.webdriver.common.by import By
from selenium.webdriver.common.keys import Keys
from selenium.webdriver.common.options import ArgOptions
from selenium.webdriver.support.ui import WebDriverWait

OUT = sys.argv[1] if len(sys.argv) > 1 else "/out"
# The landing page engine lays its window frames out for 1400x875.
SIZE = (1400, 875)

opts = ArgOptions()
opts.set_capability("browserName", "wry")
# Mounted where the .deb installs it, so the paths the app prints match a real install.
opts.set_capability("tauri:options", {"application": "/usr/bin/benchvault"})

drv = webdriver.Remote(command_executor="http://127.0.0.1:4444", options=opts)
wait = WebDriverWait(drv, 30)


def shot(name):
    drv.save_screenshot(f"{OUT}/{name}.png")
    print(f"  captured {name}.png")


# WebKitWebDriver returns "" for element.text here, so read innerText directly.
def text_present(needle):
    return lambda d: needle in (d.execute_script("return document.body.innerText") or "")


def by_text(tag, needle):
    return drv.find_element(By.XPATH, f"//{tag}[contains(., '{needle}')]")


# The header is fixed, so a plain scrollIntoView would park the heading under it.
def scroll_to(el, margin=88):
    drv.execute_script(
        "arguments[0].style.scrollMarginTop = arguments[1] + 'px';"
        "arguments[0].scrollIntoView({block: 'start'})",
        el,
        margin,
    )


# A pointer left on a button keeps its tooltip in the shot; the empty stretch
# of the header has no hover state.
def park_pointer():
    builder = ActionBuilder(drv)
    builder.pointer_action.move_to_location(1150, 28)
    builder.perform()


def tree_to_top():
    top = drv.find_element(By.XPATH, "//*[contains(text(),'All objects')]")
    drv.execute_script("arguments[0].scrollIntoView({block: 'start'})", top)


# A closing dialog keeps its overlay over the page for the length of its fade.
def unobstructed(el):
    return drv.execute_script(
        "const r = arguments[0].getBoundingClientRect();"
        "const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);"
        "return arguments[0].contains(hit);",
        el,
    )


def home():
    drv.find_element(By.XPATH, "//header//a[contains(., 'BenchVault')]").click()
    wait.until(text_present("Most recently updated"))
    tree_to_top()


def expand_tree():
    # Each pass reveals the next level of folders.
    for _ in range(4):
        chevrons = drv.find_elements(By.CSS_SELECTOR, "[aria-label='Expand']")
        if not chevrons:
            break
        for c in chevrons:
            try:
                c.click()
            except Exception:
                pass  # a re-render can detach the node mid-loop; next pass gets it
        time.sleep(0.3)
    tree_to_top()


def library():
    wait.until(text_present("3DBenchy"))
    wait.until_not(text_present("0 objects across 0 folders"))
    expand_tree()
    park_pointer()
    time.sleep(1.5)  # card thumbnails
    shot("library")


def object_preview():
    drv.find_element(By.XPATH, "//*[contains(text(),'Mexican skull')]").click()
    wait.until(text_present("STL preview"))
    park_pointer()
    time.sleep(6)  # llvmpipe needs a moment for the first WebGL frames
    shot("object")


def gcode_and_notes():
    drv.find_element(By.XPATH, "//nav//*[contains(text(),'3DBenchy')]").click()
    wait.until(text_present("GCode files"))
    for btn in drv.find_elements(By.CSS_SELECTOR, "[aria-label='Expand details']"):
        btn.click()
    by_text("button", "NOTES.md").click()
    wait.until(text_present("Benchy log"))
    time.sleep(0.5)
    scroll_to(by_text("h4", "GCode files"))
    park_pointer()
    time.sleep(1)
    shot("gcode")


def search():
    home()
    box = drv.find_element(By.CSS_SELECTOR, "input[placeholder^='Search objects']")
    box.click()
    box.send_keys("holder")
    wait.until(lambda d: len(d.find_elements(By.CSS_SELECTOR, "[role='option']")) > 2)
    time.sleep(0.5)
    shot("search")
    box.send_keys(Keys.ESCAPE)


def import_dialog():
    home()
    by_text("button", "Import from URL").click()
    field = wait.until(
        lambda d: d.find_element(By.CSS_SELECTOR, "input[placeholder^='https://www.thingiverse.com']")
    )
    field.send_keys("https://codeberg.org/owner/gridfinity-bins")
    park_pointer()
    time.sleep(0.8)
    shot("import")
    field.send_keys(Keys.ESCAPE)


def ai_access():
    settings = drv.find_element(By.CSS_SELECTOR, "[aria-label='Settings']")
    wait.until(lambda d: unobstructed(settings))
    settings.click()
    wait.until(text_present("AI access (MCP)"))
    by_text("label", "Enable MCP server").click()
    wait.until(text_present("Connect Claude Code"))
    scroll_to(by_text("h4", "AI access (MCP)"))
    park_pointer()
    time.sleep(1)
    shot("ai-access")


failed = []
try:
    drv.set_window_size(*SIZE)
    for step in (library, object_preview, gcode_and_notes, search, import_dialog, ai_access):
        try:
            step()
        except Exception as e:
            failed.append(step.__name__)
            drv.save_screenshot(f"{OUT}/99-failure-{step.__name__}.png")
            print(f"FAIL {step.__name__}: {type(e).__name__}: {e}")
finally:
    drv.quit()

if failed:
    sys.exit(1)
print("OK")
