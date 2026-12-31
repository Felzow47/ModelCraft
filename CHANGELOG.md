# Changelog

## Next version

Revit sheets and views:

- Views follow their display style: wireframe, hidden line, shaded or consistent colours, with the materials' colours and light close to Revit's.
- Line weights, colours, halftones and line patterns are much closer to Revit's prints, dashed lines included.
- Ducts and pipes hidden by others are drawn dashed, with the gap left where they cross, as the project's mechanical settings ask.
- Ducts and pipes have their centre lines and their rise and drop symbols; flexible ones have their folds.
- Surface patterns on round ducts and pipes, filled regions and hatches are drawn as Revit lays them.
- Schedules and title blocks: borders, row heights, headings and wrapped texts are closer to Revit's.
- Tags, dimensions, keynotes, callouts, section marks, grids and levels are shown, hidden and placed more like Revit does.
- Views and schedules placed on no sheet are drawn when you open them. Schedule rows are computed from the model, where the file only keeps part of them.

Revit 3D:

- Clicking an element shows what it is: id, category, family, type, level, workset and system. The model tree names elements by family and type.
- Faces have the colour and the transparency of their material.
- 3D views open in their own display style. A button on the view switches to your own lighting and edges.
- The insulation of ducts, pipes and their fittings is shown, and hidden with them.
- Families follow the sizes of their type much better: elbows, transitions, flanges, nested families, repeated parts, voids.
- Elements with no volume in Revit are no longer shown as boxes.

Speed:

- Large Revit models are read on several processor cores, and sheets are drawn by the graphics card.

Known limits:

- Realistic views are shown as shaded ones, and cast shadows are not drawn.
- A selected element does not show all of its Revit properties yet.
- Calculated fields of a schedule stay empty.
- Some fittings and insulation still differ from Revit's shapes, or are missing.

Coming next (not in this version):

- Revit: all the properties of an element, more lists, cast shadows, and tests on many more projects.
- eDrawings: complete support. (be cause the original soft is so bad!)
- SolidWorks: closer to what SolidWorks shows.
- USD and DXF: complete support.
- Every other format ModelCraft already opens, checked one by one.
- New formats: Rhino, DWG, SketchUp and Parasolid.

## 0.4.33

- A published version is never rebuilt or replaced any more, so its files keep the hashes recorded by stores.

## 0.4.32

- Revit sheets are closer to Revit's own prints: text wrapping, visibility of dimensions and tags, clipping.
- Imported SolidWorks faces show their colours.
- ModelCraft offers its new versions at startup and installs them (Windows).
