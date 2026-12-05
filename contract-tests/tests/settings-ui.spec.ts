import { expect, test } from "@playwright/test";
import { baseURL, clientHeaders, fakeAiBaseUrl, newUserContext } from "../helpers/api";

test("an existing provider can fetch and save new models without re-entering its key", async ({ browser }) => {
    const api = await newUserContext("settings-ui-provider-models");
    try {
        await api.put("/api/settings/user", { data: { onboardingCompleted: true } });
        const created = await api.post("/api/settings/ai/providers", { data: {
            provider: "OpenAI", apiKey: "test-key", baseUrl: fakeAiBaseUrl,
            enhancementModel: "gpt-4o-mini", isDefaultEnhancement: true,
        } });
        expect(created.status()).toBe(200);
        const context = await browser.newContext({ baseURL, locale: "en-US", extraHTTPHeaders: clientHeaders(), storageState: await api.storageState() });
        try {
            const page = await context.newPage();
            await page.goto("/settings/providers");
            const column = page.getByTestId("provider-column-enhancement");
            await column.getByRole("button", { name: "Edit provider" }).click();
            const dialog = page.getByRole("dialog");
            await dialog.getByRole("button", { name: "Fetch latest models" }).click();
            await expect(dialog.getByText("Models found: 1. Save the provider to keep them.")).toBeVisible();
            await dialog.getByRole("button", { name: "Update Provider" }).click();
            await expect(dialog).not.toBeVisible();
            await page.reload();
            await column.getByRole("button", { name: "Edit provider" }).click();
            await dialog.getByRole("combobox", { name: "Default Model" }).click();
            await expect(page.getByRole("option", { name: "gpt-4o-mini" })).toBeVisible();
            await page.getByRole("option", { name: "fake-chat-1" }).click();
            await expect(dialog.getByRole("combobox", { name: "Default Model" })).toHaveText("fake-chat-1");
        } finally {
            await context.close();
        }
    } finally {
        await api.dispose();
    }
});

test("summary settings save custom prompts through user settings", async ({ browser }) => {
    const api = await newUserContext("settings-ui-prompts");
    try {
        await api.put("/api/settings/user", { data: { onboardingCompleted: true } });
        const context = await browser.newContext({ baseURL, extraHTTPHeaders: clientHeaders(), storageState: await api.storageState() });
        try {
            const page = await context.newPage();
            await page.goto("/settings/summary");
            await page.getByRole("button", { name: "Add Custom Prompt" }).click();
            await page.getByTestId("custom-summary-prompt-name").fill("Settings UI prompt");
            await page.getByTestId("custom-summary-prompt-text").fill("Summarize this transcript: {transcription}");
            await page.getByRole("button", { name: "Create", exact: true }).click();
            await expect(page.getByText("Settings UI prompt")).toBeVisible();
            await expect
                .poll(async () => {
                    const userSettings = await (await api.get("/api/settings/user")).json();
                    const prompts: { name: string }[] = userSettings.summaryPrompt?.customPrompts ?? [];
                    return prompts.some((prompt) => prompt.name === "Settings UI prompt");
                })
                .toBe(true);
        } finally {
            await context.close();
        }
    } finally {
        await api.dispose();
    }
});
