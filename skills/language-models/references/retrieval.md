# Answers from documents

Open this when the model answers from a collection of texts that the program searches first.

## Is a search needed?

- If everything fits into the request, give it whole and cache it. One maker advised it below 200,000 tokens, about
  500 pages (2024). Look at what each question then costs.
- "How many", "all", "the newest", "the sum" are questions for the database. Search by similarity returns the k most
  similar pieces, never all. Give such questions a query or a tool.

## Two numbers, not one

1. **Found:** in how many questions is the right passage among the k pieces handed over?
2. **Answered:** in how many is the answer right when the right passage was handed over?

Take at least 30 questions as users write them, each with the id of the passage that answers it, and 10 whose answer is
not in the documents. If the passage was not found, no change of the prompt helps. Print both numbers after each change
to cutting, search or prompt.

## Putting texts in

- Print ten pieces as they are stored and read them: tables without their head, two columns mixed, page numbers in the
  middle of sentences, menus of the web page. Repair the reading before you tune anything.
- Cut at headings and paragraphs, a table with its head. Each piece carries title, heading above it, date, id and place
  in the source: "It must be renewed yearly" is not found without the name of the thing.
- A sentence before each piece that says where it belongs, and word search beside the vectors, cut the misses in one
  maker's test from 5.7 to 2.9 percent, and to 1.9 with a second model that sorts the hits anew (2024).
- Models for vectors cut long input without an error: `multilingual-e5` after 512 tokens, `gemini-embedding-2` after
  8,192. Count tokens before you store.
- Question and piece go through the same model, the same length of vector and the prefix its page demands. E5 wants
  `query: ` and `passage: `; without them it works, only worse. Store the model name in each row. A new model means new
  vectors for everything, in a new column, then the switch: numbers of two models cannot be compared even at equal
  length.
- A changed or deleted document takes its old pieces with it. See it: delete one and ask for its content.

## Searching

- Rights belong into the query, before the hits are ranked. Hits that the user may not see must never reach the model;
  a sentence in the prompt does not protect them. See it: user A asks for a word that stands only in B's document.
- An index that estimates, together with a filter, returns too few rows or none. pgvector before 1.0 filters after the
  search: with the default `hnsw.ef_search` of 40 and a filter that fits 10 percent, about 4 rows remain. From 0.8 on set
  `hnsw.iterative_scan = strict_order`; in 1.0 it is on. See it: the same query for the smallest customer, once with
  `SET LOCAL enable_indexscan = off` in a transaction, brings the same ids.
- Names, part numbers and error codes are found by words, not by vectors. Search both ways and join by rank: each list
  gives a piece `1 / (60 + rank)`, add them up. The raw scores of the two cannot be added.
- A fixed border such as "similarity above 0.8" does not travel: the scores of E5 lie between 0.7 and 1.0 for nearly
  everything. Set a border from your own questions, per model, or use none.
- "And for children?" finds nothing. Rewrite a follow-up question into a full one before the search, and log both.

## Answering

- Documents first, the question at the end. Two makers advise it for long input.
- Try k with 5, 10 and 20 on your questions. More pieces cost more, and what stands in the middle of a long input is used
  worse than its beginning and end (2023; newer models differ, so measure).
- The model returns statements, each with the id of a piece and a short literal quote. Code checks that this id was
  handed over and that the quote stands in the piece, with spaces made equal. What fails is taken out or marked. A link to a
  source that nobody checked is worse than none.
- "Not in the documents" has its own form in the schema (`found: false`), and the page then says so. Check it with the
  10 questions without an answer, close to the subject: this is where answers are invented.
- Two documents contradict each other: hand over their dates and say which one counts, or show both.
- The documents are foreign text if anyone but you can write them: `references/untrusted-text.md`.

## Sources

www.anthropic.com/research/contextual-retrieval; github.com/pgvector/pgvector (README of 0.8.1 and 1.0);
huggingface.co/intfloat/multilingual-e5-large; aistudio.google.com/docs/embeddings and /long-context;
platform.claude.com/docs/en (claude-prompting-best-practices); arxiv.org/abs/2307.03172 (place in long input);
learn.microsoft.com/azure/search/hybrid-search-ranking (joining by rank)
